//! Projection of committed Session JSONL records, not a history reader.
use super::*;
use serde_json::json;

const MAX_PENDING: usize = 4096;

#[derive(Default)]
pub struct Recovery {
    pub ids: TaskIds,
    pub pending_bytes: u64,
    pub agent_sessions: Vec<Value>,
    history_len: u64,
    pending: Vec<(Event, bool)>,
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
                self.pending.push((event, false));
            } else {
                if event.state == EventState::Finished
                    && event.result.is_some()
                    && let Some((pending, delivered)) =
                        self.pending.iter_mut().find(|(pending, _)| {
                            pending.id == event.id && pending.state == EventState::Started
                        })
                    && !*delivered
                {
                    *pending = event;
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
                    && let Some((event, delivered)) = self
                        .pending
                        .iter_mut()
                        .find(|(event, delivered)| !*delivered && event.id == id)
                {
                    *delivered = true;
                    event.ok = message["background_ok"].as_bool();
                    event.state = if event.ok.is_some() {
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
        if let Some(i) = self.pending.iter().position(|(event, _)| event.id == id) {
            self.pending.remove(i);
        }
    }
    pub fn lost(&self) -> Vec<Completion> {
        self.pending
            .iter()
            .filter(|(_, delivered)| !delivered)
            .map(|(event, _)| {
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
            .filter(|(_, delivered)| *delivered)
            .map(|(event, _)| event.clone())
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
