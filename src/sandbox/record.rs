//! Canonical bounded call rows; the Session owns durable append and recovery.
use ring::digest::{SHA256, digest};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fmt::Write as _,
    io::{self, Write},
    sync::Arc,
};

const RESULT_BYTES: usize = 1024 * 1024;
const BUFFER_BYTES: usize = 64 * 1024 * 1024;

pub struct Recorder {
    enabled: bool,
    active: bool,
    step: usize,
    run: usize,
    seq: usize,
    // A fork shares only this immutable snapshot. Sync capture can also
    // alias earlier rows in the same pending batch, never a sibling's rows.
    committed: Arc<HashSet<[u8; 32]>>,
    seen: HashSet<[u8; 32]>,
    buffer: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl Recorder {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            active: false,
            step: 0,
            run: 0,
            seq: 0,
            committed: Default::default(),
            seen: Default::default(),
            buffer: Vec::new(),
            limit: BUFFER_BYTES,
            truncated: false,
        }
    }

    /// Independent, idle Run capture. Neither begin nor finish publishes rows.
    pub fn fork(&self) -> Self {
        Self {
            committed: Arc::clone(&self.committed),
            limit: self.limit,
            ..Self::new(self.enabled)
        }
    }

    /// Sync callers only: the entire batch must already be committed.
    pub fn into_next_step(mut self) -> Self {
        Arc::make_mut(&mut self.committed).extend(self.seen);
        Self {
            committed: self.committed,
            ..Self::new(self.enabled)
        }
    }

    /// Seed an idle recorder with verified, committed literal results.
    pub fn restore_hashes(&mut self, hashes: impl IntoIterator<Item = [u8; 32]>) {
        debug_assert!(!self.active);
        Arc::make_mut(&mut self.committed).extend(hashes);
    }

    pub fn begin(&mut self, step: usize, run: usize) {
        if !self.enabled {
            return;
        }
        self.active = true;
        self.step = step;
        self.run = run;
        self.seq = 0;
        self.truncated = false;
        self.buffer.clear();
    }

    pub fn rows(&self) -> &[u8] {
        &self.buffer
    }
    pub fn count(&self) -> usize {
        self.seq
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    // Each benchmark batch models a fresh Session without timing setup.
    pub fn reset_seen(&mut self, cold: bool) {
        self.committed = Default::default();
        self.seen.clear();
        if cold {
            self.seen.shrink_to_fit();
            self.buffer.clear();
            self.buffer.shrink_to_fit();
        }
    }

    fn line(&mut self, row: impl Serialize) -> anyhow::Result<()> {
        struct Bounded<'a>(&'a mut Vec<u8>, usize);
        impl Write for Bounded<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.0.len().saturating_add(buf.len()) > self.1 {
                    return Err(io::Error::other("call recording exceeds byte limit"));
                }
                self.0.try_reserve(buf.len()).map_err(io::Error::other)?;
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let start = self.buffer.len();
        let result = (|| -> anyhow::Result<()> {
            let mut writer = Bounded(&mut self.buffer, self.limit);
            serde_json::to_writer(&mut writer, &row)?;
            writer.write_all(b"\n")?;
            Ok(())
        })();
        if result.is_err() {
            self.buffer.truncate(start);
            self.active = false;
            self.enabled = false;
        }
        result
    }

    pub fn capture(&mut self, index: usize, name: &str, args_json: &str, ok: bool, bytes: &str) {
        if !self.active {
            return;
        }
        if self
            .capture_inner(index, name, args_json, ok, bytes)
            .is_err()
        {
            self.active = false;
            self.enabled = false;
        }
    }

    fn capture_inner(
        &mut self,
        index: usize,
        name: &str,
        args_json: &str,
        ok: bool,
        bytes: &str,
    ) -> anyhow::Result<()> {
        #[derive(Serialize)]
        #[serde(untagged)]
        enum Data<'a> {
            Text(&'a str),
            Alias { same_as: &'a str },
        }
        #[derive(Serialize)]
        struct Row<'a> {
            step: usize,
            run: usize,
            index: usize,
            seq: usize,
            name: &'a str,
            args: Value,
            ok: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            result: Option<Data<'a>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            error: Option<&'a str>,
            sha256: &'a str,
            truncated: bool,
        }
        let args = serde_json::from_str(args_json)?;
        let hash: [u8; 32] = digest(&SHA256, bytes.as_bytes())
            .as_ref()
            .try_into()
            .unwrap();
        let mut hex = String::with_capacity(64);
        for b in hash {
            write!(&mut hex, "{b:02x}").unwrap();
        }
        let prefix = &bytes[..bytes.floor_char_boundary(bytes.len().min(RESULT_BYTES))];
        let truncated = prefix.len() != bytes.len();
        let alias = ok && (self.committed.contains(&hash) || self.seen.contains(&hash));
        let result = ok.then(|| {
            if alias {
                Data::Alias { same_as: &hex }
            } else {
                Data::Text(prefix)
            }
        });
        if ok && !alias {
            self.seen.try_reserve(1)?;
        }
        self.line(Row {
            step: self.step,
            run: self.run,
            index,
            seq: self.seq,
            name,
            args,
            ok,
            result,
            error: (!ok).then_some(prefix),
            sha256: &hex,
            truncated,
        })?;
        if ok && !alias {
            self.seen.insert(hash);
        }
        self.seq += 1;
        self.truncated |= truncated;
        Ok(())
    }

    pub fn finish(
        &mut self,
        created: usize,
        end: &super::End,
        start_ms_epoch: u64,
        run_output_bytes: usize,
    ) {
        self.finish_row(created, end, start_ms_epoch, run_output_bytes, None)
    }

    pub fn finish_run(
        &mut self,
        record: &super::RunRecord,
        start_ms_epoch: u64,
        run_output_bytes: usize,
        identity: &str,
    ) {
        self.finish_row(
            record.created_calls(),
            record.end(),
            start_ms_epoch,
            run_output_bytes,
            Some((identity, record)),
        )
    }

    fn finish_row(
        &mut self,
        created: usize,
        end: &super::End,
        start_ms_epoch: u64,
        run_output_bytes: usize,
        native: Option<(&str, &super::RunRecord)>,
    ) {
        if !self.active {
            return;
        }
        let mut row = json!({"step":self.step,"run":self.run,"meta":{
            "start_ms_epoch":start_ms_epoch,"run_output_bytes":run_output_bytes,
            "output_policy":2,"end":end.as_str(),"incomplete":created!=self.seq || self.truncated
        }});
        if let Some((identity, record)) = native {
            row["meta"]["rust_recording_id"] = json!(identity);
            row["meta"]["output_policy"] = json!(3);
            if record.process_tools {
                row["meta"]["rust_process_tools"] = json!(true);
            }
            if record.background_tools {
                row["meta"]["rust_background_tools"] = json!(true);
            }
            if record.fetch_tools {
                row["meta"]["rust_fetch_tools"] = json!(true);
            }
            if record.mcp_tools {
                row["meta"]["rust_mcp_tools"] = json!(true);
            }
            if record.search_tools {
                row["meta"]["rust_search_tools"] = json!(true);
            }
            if record.view_tools {
                row["meta"]["rust_view_tools"] = json!(true);
            }
            if record.llm_tools {
                row["meta"]["rust_llm_tools"] = json!(true);
            }
        }
        let _ = self.line(row);
        self.active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_settlement_order_full_hash_and_aliases() {
        let mut recorder = Recorder::new(true);
        recorder.begin(1, 0);
        let long = "界".repeat(RESULT_BYTES / 3 + 1);
        recorder.capture(1, "echo", "{}", true, &long);
        recorder.capture(0, "echo", "{}", true, &long);
        recorder.capture(2, "fail", "{}", false, "nope");
        recorder.finish(4, &super::super::End::Error, 42, 32768);
        let rows: Vec<Value> = std::str::from_utf8(recorder.rows())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows[0]["index"], 1);
        assert_eq!(rows[0]["seq"], 0);
        assert_eq!(rows[0]["result"].as_str().unwrap().len(), RESULT_BYTES - 1);
        assert_eq!(rows[0]["truncated"], true);
        assert_eq!(rows[1]["seq"], 1);
        assert_eq!(rows[1]["result"]["same_as"], rows[0]["sha256"]);
        assert_eq!(rows[1]["sha256"], rows[0]["sha256"]);
        assert_eq!(rows[2]["error"], "nope");
        assert!(rows[2].get("result").is_none());
        assert_eq!(rows[3]["meta"]["incomplete"], true);
        let hash = rows[0]["sha256"].clone();
        recorder.begin(2, 0);
        recorder.capture(0, "echo", "{}", true, &long);
        let row: Value = serde_json::from_slice(recorder.rows()).unwrap();
        assert_eq!(row["result"]["same_as"], hash);
    }

    #[test]
    fn forks_ignore_even_finished_unpublished_rows() {
        let mut parent = Recorder::new(true);
        parent.restore_hashes([digest(&SHA256, b"published").as_ref().try_into().unwrap()]);
        parent.begin(1, 0);
        parent.capture(0, "echo", "{}", true, "pending");
        let active = parent.fork();
        parent.finish(1, &super::super::End::Ok, 0, 32768);
        for mut child in [active, parent.fork()] {
            assert!(child.rows().is_empty());
            assert_eq!(child.count(), 0);
            child.begin(1, 1);
            child.capture(0, "echo", "{}", true, "pending");
            child.capture(1, "echo", "{}", true, "published");
            let mut rows = serde_json::Deserializer::from_slice(child.rows()).into_iter::<Value>();
            assert_eq!(rows.next().unwrap().unwrap()["result"], "pending");
            assert!(rows.next().unwrap().unwrap()["result"]["same_as"].is_string());
        }
        assert!(!Recorder::new(false).fork().enabled());
    }

    #[test]
    fn disabled_and_failed_capture_never_publish_partial_rows() {
        let mut disabled = Recorder::new(false);
        disabled.begin(1, 0);
        disabled.capture(0, "echo", "{}", true, "1");
        disabled.finish(1, &super::super::End::Ok, 0, 32768);
        assert!(disabled.rows().is_empty());
        let mut recorder = Recorder::new(true);
        recorder.begin(1, 0);
        recorder.capture(0, "echo", "{}", true, "1");
        let before = recorder.rows().to_vec();
        recorder.capture(1, "echo", "{", true, "2");
        assert!(!recorder.enabled());
        assert_eq!(recorder.rows(), before);
    }

    #[test]
    fn bounded_recording_failure_does_not_change_delivered_js_value() {
        use super::super::{Capabilities, Limits, run_inner};
        use std::{
            cell::RefCell,
            rc::Rc,
            sync::{Arc, atomic::AtomicBool},
        };
        struct Host;
        impl Capabilities for Host {
            fn names(&self) -> &[&str] {
                &["echo"]
            }
            fn call(&self, _: &str, args: Value, _: &Arc<AtomicBool>) -> Result<Value, String> {
                Ok(args)
            }
        }
        let recorder = Rc::new(RefCell::new(Recorder::new(true)));
        recorder.borrow_mut().limit = 32;
        recorder.borrow_mut().begin(1, 0);
        let r = run_inner(
            "const v=await tools.echo({n:42});v.n",
            Arc::new(AtomicBool::new(false)),
            Limits::default(),
            Arc::new(Host),
            None,
            Some(recorder.clone()),
            None,
        );
        assert_eq!(r.end, super::super::End::Ok);
        assert_eq!(r.value.as_deref(), Some("42"));
        assert!(!recorder.borrow().enabled());
        assert!(recorder.borrow().rows().is_empty());
    }
}

#[cfg(test)]
mod concurrent_fixture {
    use super::*;
    #[test]
    fn concurrent_mock_recorders_transfer_owned_rows_without_interleaving_runs() {
        let (send, recv) = std::sync::mpsc::channel();
        let root = Recorder::new(true);
        let workers = (0..2)
            .map(|run| {
                let send = send.clone();
                let mut recorder = root.fork();
                std::thread::spawn(move || {
                    recorder.begin(1, run);
                    let result = json!({"fixture":run}).to_string();
                    recorder.capture(0, "echo", "{}", true, &result);
                    recorder.finish(1, &super::super::End::Ok, 0, 32768);
                    send.send(recorder.rows().to_vec()).unwrap();
                })
            })
            .collect::<Vec<_>>();
        drop(send);
        let mut runs = Vec::new();
        for rows in recv {
            let rows = std::str::from_utf8(&rows)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["run"], rows[1]["run"]);
            assert_eq!(rows[0]["seq"], 0);
            assert_eq!(rows[1]["meta"]["incomplete"], false);
            runs.push(rows[0]["run"].as_u64().unwrap());
        }
        for worker in workers {
            worker.join().unwrap();
        }
        runs.sort_unstable();
        assert_eq!(runs, [0, 1]);
    }
}
