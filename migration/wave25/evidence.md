# Wave 25 · M9–M12 integration readiness

**Hold acceptance.** Static comparison: Rust `37577a851f944fc4fd8176d9f6a1049e5a20c7d7` (includes Wave 24) vs Zig 0.34.0 `87d4578afce2723267de4599b8df178185e200c8`. No builds or tests run. `migrate.py next` selects background. This is a source map, not a pass report or a ledger update.

| Due slice | Groups | With ledger links | Integration decision |
|---|---:|---:|---|
| M9 background | 36 | 36 | All 104 links resolve to just 35 distinct path/symbol pairs. Several test the opposite capability or a fixture only. |
| M10 extensions | 4 | 0 | First mechanical stop after M9: `config.edit-extensions`. Five plan scripts exceed the four inherited groups. |
| M11 replay-images | 9 | 0 | Real wire and recording evidence exists outside the named gate. |
| M12 tui | 8 | 1 | Only `files.undo-pty-commands` linked; its Rust unit does not launch a PTY. |

Below: exact `due` buckets, not cumulative counts. Python anchors omit `tests/parity/test_`, `.py` and method prefix `test_`; Rust names are literal. Each row gives **existing assertions → what they do not prove**. Scope restrictions are not requests to enable more authority.

## M9 · background

Default suite **background**; Rust jobs and inbox tests in `src/background/{jobs,tests}.rs`.

| Case IDs | Evidence → remaining pinned assertion |
|---|---|
| `stream-idle.test_tools_llm_retries_after_partial_reply`, `stream-idle.test_child_inherits_timeout_without_rereading_config`, `session.limits-child-inheritance` | `tool_free_query_and_child_retry_partial_without_rereading_timeout`, `query_and_tool_free_agent_concurrency_with_real_loopback_workers`: partial retry, inherited timeout and admission. Not Zig limits after poisoned config **inside** child calls to llm. |
| `openai.json-object`, `responses.tool-free-json`, `background.llm-tool-free-protocols` | `json_retry_bills_completed_attempts_and_admission_limits`, `json_retry_exhaustion_keeps_input_and_bills_one_failed_call`, `codex_strict_schema_and_developer_prompt_without_parent_tools`: Chat json_object, strict schema, retry billing. Compare Zig Responses instructions placement vs developer input; retain queued/inflight signal cancellation and override cases from test_llm.py. |
| `providers.custom-child-inheritance`, `auth.child-stored-key-inheritance` | `custom_provider_stored_key_snapshot_is_not_reread_by_child`: changes synthetic key and breaks config after resolution; requests retain original bearer/model. Not PTY sign-in or full custom child tool inheritance. |
| `codex.child-and-llm`, `codex-ws.fork-background` | Strict-schema test above + `codex_fork_child_uses_independent_websocket_transport`: two handshakes, shared cache key, no prior response ID **and no tools**. Not a tool-bearing Codex fork. |
| `session.compact-background-source-and-fork`, `session.history-fork-snapshot`, `background.agent-fork-data-only` | `compaction_pins_real_user_not_background_or_undo_source` (session/context.rs), `tool_free_fork_uses_owned_snapshot_and_unpaired_tool_placeholder`, `fork_second_run_omits_current_real_results`. Split evidence; need queued fork frozen across compaction and competing inherited file versions (test_agent_fork.py). |
| `background.agent-reuse-data-only`, `log.background-source-task-recovery` | `resume_tool_free_foreground_then_background_after_parent_restart`, `actual_resume_recovers_lost_and_completed_queued_results_and_bills_once`, `recovery_torn_and_explicit_empty_and_compaction`: mapping, lost vs queued, receipt repair. Not kill during busy continuation, tool cancellation then reuse or cross-process lock release (test_agent_reuse.py). |
| `background.agent-tool-free-child`, `background.agent-owned-background`, `session.child-progress-fork-and-cancellation` | `tool_free_agent_has_actual_child_log_and_inherited_provider_snapshot`, `background_tool_free_agent_wait_delivers_actual_result_and_usage_once`, `stopping_tool_free_child_cancels_its_actual_request_and_records_failed_result`: real child request/log, not test_agent.py process crash/partial NDJSON, multi-Run changes or test_background_agent.py descendant cleanup. |
| `sandbox.test_subagent_inherits_the_sandbox`, `platform.hooks-child-delivery` | `tool_free_child_never_executes_a_child_tool_call`, `tool_free_child_has_no_host_hooks_and_root_turn_hook_runs_once` (Linux): denial and root-only hook are intentional. No child action means no inherited sandbox test or child after-edit report. |
| `files.undo-agents`, `files.undo-background_agent`, `files.undo-limits_do_not_block_child_writes`, `files.undo-unwritable_snapshots_do_not_block_child_writes` | Same denial + tests/file_workflows.rs `undo_path_limit_and_interference_are_barriers`, `unavailable_snapshot_storage_is_a_barrier_but_does_not_block_file_effects`. Parent barriers + successful child text ≠ actual child writes, shared undo or continued child edits under snapshot failure. |
| `background.owned-lifecycle`, `background.wait-and-stop` | `queued_cancellation_never_launches_work_and_completed_work_is_not_canceled`, `real_owned_stop_is_not_success_and_is_idempotent`, tests/background_recording.rs `pending_wait_is_recorded_on_settlement_and_cancellation_is_not_success`. Preserve distinction between canceled and already finished; also need concurrent stop/join and Turn-canceled waits at Session boundary. |
| `background.approved-local-process`, `platform.local-process-background`, `sandbox.test_background_bash_is_sandboxed` | Linux `actual_background_approved_process_cannot_read_outside_workspace`, `real_approved_background_wait_receipt_and_idempotent_consumption`: isolated approved commands only. `detached_survives_normal_turn_and_stop_is_idempotent` invokes **background_fixture**; not detached process groups across Turns. Zig bash/registry.zig revision + exact command/cwd supersession and exclusions unproven. |
| `sandbox.auto-background-threshold`, `background.run-lifecycle-safe-scope` | `deterministic_owned_run_workers_enforce_eight_slots_and_join_on_cancel` tests 50→150 ms for one pending tool and rejects ninth mock. Zig test_background_run.py expects ninth **foreground**, real overlap retaining await/console/cwd/replay, supersession and cancellation. Explicit jobs ≠ automatic whole-JS-Run yielding (intentionally absent). |
| `sandbox.recorder-concurrent-host-flush` | sandbox/record.rs `concurrent_mock_recorders_transfer_owned_rows_without_interleaving_runs` checks owned rows, not live concurrent host flush in completion order and restore of prior Steps. |
| `session.prompt-background-delivery`, `background.delivery-fifo-and-billing`, `background.inbox-mixed-fifo` | `user_and_tool_delivery_own_output_and_utf8_carry`, `step_limit_settles_owned_job_without_an_extra_model_request`, `jobs_acknowledge_mixed_fifo_only_after_persistence`, `jobs_background_flush_and_scoped_wait_leave_input_unacknowledged`. Insert/fold, accounting and rollback ≠ assertion on actual system guidance. Verify real interleaved completions + typed input through failed receiving Step. |
| `background.progress-order-and-masking` | `completion_text_is_masked_before_utf8_clipping_and_tasks_keep_creation_order`: not progress.zig coalescing, immediate terminal drain, restart isolation or stalled-stream display. |

## M10 · extensions

[Wave 24's detailed matrix](../wave24/extensions-evidence.md) predates integration. Retain its pin-side checks, **not** its claims of absent Session bindings.

| Case IDs | Evidence → remaining pinned assertion |
|---|---|
| `config.edit-extensions` | `skill_switches_preserve_source_spans_and_validate_before_writing`, `mcp_switches_preserve_definition_bytes_and_other_config_edits`, extensions `local_install_switches_duplicate_and_uninstall`. Combine same-name plugin/skill independence, nested MCP preservation and invalid toggle byte equality. |
| `config.parse-extensions` | `config_reference_valid_and_invalid_cases`, `standalone_errors_point_to_fields_or_conflicting_section`, extensions `standalone_mcp_header_preserves_declaration_order`. MCP order ≠ skill declaration order (sorted Rust sets); check reverse order, duplicate/nonboolean switches and exact lines. |
| `session.skills-snapshot-and-mentions` | extensions `selected_index_and_frozen_resume`, `explicit_mentions_commit_body_and_replay_without_read`, `indexed_skill_reads_obey_workspace_roots`; Wave 24 plugin_completion `native_first_then_enabled_package_and_expanded_request`. Check late-created/replaced skill without /new, exact expansion metadata and child/fork snapshot after disable. |
| `session.host-fetch-contract` | extensions `fetch_redirect_raw_and_offline_replay`; Wave 24 fetch_compression `negotiate_each_hop_and_render_decoded_text`, `bad_streams_and_decoded_limits_reject_in_run`. Explicit same-origin grant, gzip/zlib deflate, not zstd. Join Zig test_session.py:773–783 in one ask: final URL, Accept/Markdown, stalled 300 ms (<2.5 s total), clean 1 MiB raw and exact JSON truncation error. |

Additional plan contracts, not extra ledger IDs:

- **test_mcp.py** → Wave 24 session_mcp `discovery_call_invalidation_and_offline_replay`, `disabled_mcp_and_resumed_session_require_live_grant`, `mcp_images_share_view_budget_and_replay_metadata_only`. Exact enabled HTTP endpoint + live grant; relist, shared four-image budget, no replay traffic. Asserts **no Authorization**, not pin's synthetic bearer matrix. Protocol mocks ≠ modern/legacy JSON/SSE through Session, sandboxed stdio, plugin templates or child dispatch.
- **test_plugins.py, test_skills.py, test_skill_mentions.py** → above + extensions `cli_uninstall_reinstall_preserves_frozen_command_root`, tui `inline_and_slash_skill_menus_scroll_without_enabling`. Directory install only; local Git URI rejection conflicts with pin. Snapshot clone ≠ child inheritance.
- **test_web_search.py** → Wave 24 session_search `openai`, `codex`, `anthropic`, `unsupported`, `argument_errors_never_dispatch`, `deepseek_and_offline_replay` (1/1/0, unchanged request counts). Opt-in only. Single hit/count 10 ≠ pin's ordered pair/count 2; keep quote/date fallback and answered-without-search on actual wire.

## M11 · replay-images

**U** = user_images, **R** = replay_images. Running R alone misses the wire tests.

| Case IDs | Evidence → remaining pinned assertion |
|---|---|
| `openai.images`, `responses.images`, `anthropic.images` | U `view_chat_groups_sibling_results_before_image`, `view_openai_responses_tool_output_array`, `view_xai_responses_user_follow_up`, `view_anthropic_nested_result_and_resume`: distinct ordering/containers. Verify pinned cache breakpoint and stored-reference compatibility, not just successful decoding. |
| `provider.vision`, `codex-ws.images` | `provider_model_catalogs_and_explicit_effort`, U `view_without_vision_returns_refusal_not_pixels`, `codex_websocket_image_history`, `codex_mixed_image_history_budget`, provider_protocols `websocket_view_incremental_and_full_replay`. Selected models ≠ complete provider/custom declaration table. |
| `log.recorded-images-and-call-sidecar`, `sandbox.run-image-handoff` | U `concurrent_view_limit_and_metadata_only_offline_replay`, `confined_references`, session_mcp image test above. Metadata-only replay without pixels is deliberate. Quota failure ≠ run.zig allocation failure leaving Outcome owned by Job; check canonical Zig log + sidecar. |
| `sandbox.recorder-durable-host-recovery` | files `actual_file_call_record_and_offline_replay`, Wave 24 `resume_compacts_interleaved_completions_in_physical_order`, `interleaved_restore_lock_and_partial_write_leave_original_intact`; R `record_opt_in_resume_and_orphan_recovery`. Recovery of supplied rows ≠ killing a live second Run, restoring only committed hashes, child/fork sidecar isolation or concurrent flush. |
| `sandbox.virtual-replay-contract` | R `race_and_global_indices_without_effects`, `first_argument_divergence`, `script_lookup_and_unrecorded_rejection`, `missing_meta_and_explicit_termination`, `record_then_offline_replay_exact_result`; Wave 24 `mcp_search_native_and_pinned_call_shapes_and_settlements`, `native_mcp_and_search_capabilities`. Distinguish synthetic records from actual dispatch; retain test_replay.py pending vs completed background rerun, patch + hook, detached replay without execution. |

Zig test_images.py also exercises path/empty paste and Ctrl-Y clipboard. tui `explicit_image_selection_and_resume` tests explicit selection, not ambient clipboard integration.

## M12 · tui

Default **tui** (POSIX PTY); non-PTY evidence identified separately.

| Case IDs | Evidence → remaining pinned assertion |
|---|---|
| `codex-ws.tui`, `config.edit-ui` | provider_protocols `websocket_cancellation_closes_socket`, `codex_fast_requests_sse_websocket_and_fallback`; config unit `codex_fast_writeback_is_scoped_and_preserves_crlf`; `simple_mode_and_recovery`. Not PTY stale reconnect, Escape cancellation, /fast toggle to next frame or persisted simple mode (local bool). |
| `codex-usage.parser-and-consumer` | No matching end-to-end symbol found. Token accounting ≠ /usage: Zig codex_usage.zig two bounded windows, absent windows; test_provider_login.py checking → available/unavailable, three mock GETs, zero model requests. |
| `config.model-pty-selection` | `local_model_catalog_is_read_only`, `model_switch_is_durable_at_idle_and_retains_context`, `model_switch_unavailable_leaves_old_provider_and_log`: Session checkpoint survives resume while config explicitly unchanged; not global selection/reset. |
| `auth.login-pty-key-entry-endpoint-discovery` | `first_run_login_guides_into_tui_without_echoing_key`, `first_run_reuses_codex_cli_only_after_consent`, `explicit_endpoint_model_selection_before_first_turn`. Preconfigured endpoint ≠ adding one, fetching model list, /provider status or browser-choice flow. |
| `files.undo-pty-commands`, `platform.hooks-native-pty` | tui.rs `session_commands_never_queue_and_switch_waits_for_ack`, files `actual_undo_conflict_is_atomic_and_resume_has_no_old_undo`, platform_process `cancelled_turn_runs_configured_status_hook_once`. Need PTY busy/conflict/history/canceled edit undo and hook status/notice on cancellation. |
| `background.interjections-native-tui` | Wave 24 `interjections_reach_next_step_in_one_turn`, `interjection_at_step_limit_returns_to_draft`: two inputs, Step 1→2, separate/folded, resume and byte checks. `background_wait_handoff_keeps_queued_preview` ≠ interrupting dedicated wait. Missing isolated side request while model/Run blocked, cancel without canceling parent or leaking into history. |

Plan scripts: `at_files`, `cross_screen_selection`, `scrollbar_drag`, `click_and_ctrl_o_open_single_runs`, `incremental_stream`, `large_paste_and_editor` cover portions of test_at_files/test_tui_mouse/test_tui_stream. Retain interleaved edit/bash rendering and reload, redraw bound and orbital activity. For test_prediction, Rust `prediction_is_only_an_editable_ghost_and_late_generations_are_dropped` injects UI events; no provider prediction/abstention proof.

## Wave 25 only · unverified integration checks

No incoming worktree changes credited. Main: after landing, map each new symbol to the residual above and rerun its real boundary, including negative controls. Prioritize (1) live job cancellation/receipt ordering and crash recovery, (2) grant absent/revoked vs recorded extension and image replay with zero extra traffic, (3) PTY blocked-Turn input, cancellation and persisted settings. Require an explicit maintainer decision on restricted capabilities vs pin; don't treat a denial, mock or skipped platform as equivalent. Only then reconcile empty/stale links and run the cumulative gate separately.

## Local reproduction (repository root)

Read-only inventory; repeat `show` for each reference printed, plus plan scripts:

```sh
git rev-parse HEAD
git -C /Users/derekyang/mycode/nib-code show 87d4578afce2723267de4599b8df178185e200c8:tests/test_background_run.py
python3 -B - <<'PY'
import json, pathlib, re
cases = json.load(open("migration/cases.json"))["cases"]
for task in json.load(open("migration/plan.json"))["tasks"][8:12]:
    rows = [c for c in cases if c["due"] == task["id"]]
    refs = [(t["path"], t["symbol"]) for c in rows for t in c["tests"]]
    print(task["id"], len(rows), len(refs), len(set(refs)), task["reference_tests"])
    for c in rows: print(c["id"], c["reference"], c["tests"])
    for p, n in set(refs):
        assert re.search(r"\b(?:def|fn) " + re.escape(n) + r"\(", pathlib.Path(p).read_text()), (p,n)
PY
```

For main only, **not run**: existing matching debug binary and example fixtures required. Offline local mocks, fresh homes, no builds. Record skips separately (POSIX PTY/storage; Linux native isolation for approved jobs/hooks).

```sh
(
  set -eu
  d=$(mktemp -d); trap 'rm -rf "$d"' EXIT
  for suite in background extensions session_mcp session_search fetch_compression plugin_completion replay_images user_images tui; do
    env -i PATH="$PATH" HOME="$d" NIB_HOME="$d/nib" CODEX_HOME="$d/codex" TMPDIR="$d" \
      NIB_TEST_BIN="$PWD/target/debug/nib" NIB_BACKGROUND_TEST_BIN="$PWD/target/debug/examples/background_fixture" \
      python3 -B "tests/parity/test_$suite.py" -v
  done
  env -i PATH="$PATH" HOME="$d" NIB_HOME="$d/nib" CODEX_HOME="$d/codex" TMPDIR="$d" \
    NIB_TEST_BIN="$PWD/target/debug/nib" NIB_FILE_TEST_BIN="$PWD/target/debug/examples/file_workflows" \
    python3 -B tests/parity/test_files.py -v -k interleaved
)
```
