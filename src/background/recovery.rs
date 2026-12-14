//! Projection of committed Session JSONL records, not a history reader.
use super::*;
use serde_json::json;

const MAX_PENDING: usize = 4096;

struct Pending {
    event: Event,
    delivered: bool,
    finish_order: Option<usize>,
}

#[derive(Default)]
pub struct Recovery {
    pub ids: TaskIds,
    pub pending_bytes: u64,
    pub agent_sessions: Vec<Value>,
    history_len: u64,
    pending: Vec<Pending>,
    next_finish: usize,
    pub needs_repair: bool,
}

impl Recovery {
    /// Offline fixture reader. Newline is the commit boundary; a torn line
    /// followed by another ordinary record is invalid unless repaired.
    pub fn from_jsonl(input: &str) -> Result<Self> {
        let mut state = Self::default();
        for line in input.split_inclusive('\n') {
            if !line.ends_with('\n') {
                state.needs_repair = true;
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(record) => state.observe(&record)?,
                Err(_) => state.needs_repair = true,
            }
        }
        Ok(state)
    }

    /// Feed a complete record from the Session reader. Independent records
    /// change neither history length nor byte carryover. Explicit delivery
    /// receipts override legacy message metadata, even for an empty array.
    pub fn observe(&mut self, record: &Value) -> Result<()> {
        ensure!(record.is_object(), "invalid Session record");
        if record["repair"] == true {
            self.needs_repair = false;
            return Ok(());
        }
        if !record["hook"].is_null() || !record["source"].is_null() {
            return Ok(());
        }
        ensure!(!self.needs_repair, "unrepaired Session record");
        if let Some(calls) = record["calls"].as_array() {
            for call in calls {
                if let Some(id) = call["id"].as_str() {
                    self.ids.observe(id)?;
                }
            }
        }
        if !record["task_ids"].is_null() {
            self.ids
                .merge(serde_json::from_value(record["task_ids"].clone())?)?;
        }
        if !record["agent_session"].is_null() {
            let mapping = &record["agent_session"];
            self.ids
                .observe(mapping["id"].as_str().context("missing agent ID")?)?;
            ensure!(
                self.agent_sessions.len() < MAX_PENDING,
                "too many agent mappings"
            );
            self.agent_sessions.push(mapping.clone());
            return Ok(());
        }
        if !record["background"].is_null() {
            let event: Event = serde_json::from_value(record["background"].clone())?;
            self.ids.observe(&event.id)?;
            if event.state == EventState::Started {
                ensure!(
                    self.pending.len() < MAX_PENDING,
                    "too many unfinished background tasks"
                );
                self.pending.push(Pending {
                    event,
                    delivered: false,
                    finish_order: None,
                });
            } else {
                if event.state == EventState::Finished
                    && event.result.is_some()
                    && let Some(pending) = self.pending.iter_mut().find(|pending| {
                        pending.event.id == event.id && pending.event.state == EventState::Started
                    })
                    && !pending.delivered
                {
                    pending.event = event;
                    pending.finish_order = Some(self.next_finish);
                    self.next_finish = self
                        .next_finish
                        .checked_add(1)
                        .context("finish order overflow")?;
                } else {
                    self.settle(&event.id);
                }
            }
            return Ok(());
        }
        if !record["bash"].is_null() {
            self.ids
                .observe(record["bash"]["id"].as_str().context("missing bash ID")?)?;
            return Ok(());
        }
        for key in ["task_stop", "sandbox_unavailable", "diagnostic"] {
            if !record[key].is_null() {
                return Ok(());
            }
        }
        if !record["transport_fallback"].is_null()
            && record["messages"].as_array().is_none_or(Vec::is_empty)
        {
            return Ok(());
        }

        let from = record["from"].as_u64().unwrap_or(0);
        ensure!(from <= self.history_len, "invalid Session history offset");
        let messages = record["messages"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let model_step = !record["model_ms"].is_null();
        if record["deliveries"].is_null() {
            for message in messages {
                if message["source"] != "background" {
                    continue;
                }
                if let Some(id) = message["background_id"].as_str()
                    && let Some(pending) = self
                        .pending
                        .iter_mut()
                        .find(|pending| !pending.delivered && pending.event.id == id)
                {
                    pending.delivered = true;
                    pending.event.ok = message["background_ok"].as_bool();
                    pending.event.state = if pending.event.ok.is_some() {
                        EventState::Finished
                    } else {
                        EventState::Lost
                    };
                }
            }
        }
        // Replacement/compaction and inherited fork history are not fresh
        // delivery or billing facts.
        if from == self.history_len && record["forked_from"].is_null() {
            if !record["deliveries"].is_null() {
                let deliveries = record["deliveries"]
                    .as_array()
                    .context("invalid deliveries")?;
                if model_step {
                    self.pending_bytes = 0;
                }
                for value in deliveries {
                    let delivery: Delivery = serde_json::from_value(value.clone())?;
                    ensure!(
                        delivery.event.state != EventState::Started,
                        "nonterminal delivery"
                    );
                    self.ids.observe(&delivery.event.id)?;
                    self.settle(&delivery.event.id);
                    if delivery.via != Via::Wait {
                        self.add_bytes(delivery.output_bytes)?;
                    }
                }
            } else {
                for message in messages {
                    if message["source"] == "background" {
                        self.add_bytes(message["content"].as_str().unwrap_or("").len() as u64)?;
                    }
                }
                if model_step {
                    self.pending_bytes = 0;
                }
            }
        }
        self.history_len = from
            .checked_add(messages.len() as u64)
            .context("history length overflow")?;
        Ok(())
    }

    fn add_bytes(&mut self, bytes: u64) -> Result<()> {
        self.pending_bytes = self
            .pending_bytes
            .checked_add(bytes)
            .context("background byte overflow")?;
        Ok(())
    }
    fn settle(&mut self, id: &str) {
        if let Some(i) = self
            .pending
            .iter()
            .position(|pending| pending.event.id == id)
        {
            self.pending.remove(i);
        }
    }
    pub fn lost(&self) -> Vec<Completion> {
        let mut pending: Vec<_> = self
            .pending
            .iter()
            .filter(|pending| !pending.delivered)
            .collect();
        // Durable completions were already enqueued before the process ended.
        // Keep their recorded terminal order; synthetic lost results follow in
        // creation order. The underlying pending list remains in creation order
        // so legacy receipts still settle the oldest generation of a reused ID.
        pending.sort_by_key(|pending| pending.finish_order.unwrap_or(usize::MAX));
        pending
            .into_iter()
            .map(|pending| {
                let event = &pending.event;
                if event.state == EventState::Finished
                    && let Some(result) = &event.result
                {
                    let text = if result.starts_with("[background ") {
                        result.clone()
                    } else {
                        format!(
                            "[background {} {} finished]\n{result}",
                            event.kind.name(),
                            event.id
                        )
                    };
                    Completion {
                        event: event.clone(),
                        text,
                        run_scope: None,
                    }
                } else {
                    Completion::lost(event)
                }
            })
            .collect()
    }
    /// Old logs may contain a committed result message without a terminal
    /// lifecycle event. Repair only the event, never deliver the message again.
    pub fn repairs(&self) -> Vec<Event> {
        self.pending
            .iter()
            .filter(|pending| pending.delivered)
            .map(|pending| pending.event.clone())
            .collect()
    }
    /// Log-shaped repair records. The integrator owns durable append and
    /// history/context accounting for the lost messages.
    pub fn repair_records(&self) -> Vec<Value> {
        self.repairs()
            .iter()
            .map(|event| json!({"background":event}))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovered_completions_follow_terminal_order_then_unfinished_creation_order() {
        let records = [
            json!({"background":{"id":"a1","kind":"agent","state":"started"}}),
            json!({"background":{"id":"r1","kind":"run","state":"started"}}),
            json!({"background":{"id":"b1","kind":"bash","state":"started"}}),
            json!({"background":{"id":"b1","kind":"bash","state":"finished","ok":true,"result":"first"}}),
            json!({"background":{"id":"a2","kind":"agent","state":"started"}}),
            json!({"background":{"id":"a1","kind":"agent","state":"finished","ok":false,"result":"second"}}),
        ];
        let text = records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>();
        let mut recovery = Recovery::from_jsonl(&text).unwrap();
        let mut book = TaskBook::resume(Limits::default(), &recovery).unwrap();
        let batch = book.commit(Via::Insert, &[], false, 0, |_| Ok(())).unwrap();
        assert_eq!(
            batch
                .deliveries
                .iter()
                .map(|d| (d.event.id.as_str(), d.event.state, d.event.ok))
                .collect::<Vec<_>>(),
            [
                ("b1", EventState::Finished, Some(true)),
                ("a1", EventState::Finished, Some(false)),
                ("r1", EventState::Lost, None),
                ("a2", EventState::Lost, None),
            ]
        );
        assert!(batch.messages[0].content.ends_with("first"));
        assert!(batch.messages[1].content.ends_with("second"));
        recovery
            .observe(&json!({"messages":batch.messages,"deliveries":batch.deliveries}))
            .unwrap();
        assert!(recovery.lost().is_empty());
        assert_eq!(recovery.pending_bytes, book.pending_bytes());
    }
}
