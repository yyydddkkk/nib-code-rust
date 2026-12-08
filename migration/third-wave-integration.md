# Third-wave integration

Base: `b169948`. Merged m12 (resolved provider/model resume and durable continuation), m13 (opt-in frozen extension snapshots) and m14 (restored TUI transcript and input history). The three branches merged without textual conflicts. Their handoff notes retain the remaining compatibility gaps.

Validation on macOS: formatting, strict Clippy, 110 Rust tests, and debug build passed. The Python regression run passed all suites except a provider mock race: the HTTP/1.1 fixture treated an expected connection reset during failed-request teardown as a server error. The fixture now distinguishes connection teardown from other handler exceptions; all 14 provider protocol tests passed on rerun. All 244 currently implemented Python tests have passing results. No live provider or credential data was used.

The full migration gate still requires the native pending TCP connect cancellation case and maintainer review. Independent host services, mock background lifecycle, external extension capabilities, and full platform/release parity are not complete product integrations. No acceptance or cutover performed.
