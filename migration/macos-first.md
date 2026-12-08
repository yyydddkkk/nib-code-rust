# macOS-first validation

The maintainer has requested macOS as the first product readiness target. Native Linux and Windows validation and distribution are deferred; retain the existing platform requirements and fixtures, and do not record those platforms as passing. This is a scheduling decision, not a change to the pinned Zig baseline or an acceptance record.

- Continue independent implementation and integration on the macOS development checkout. Run formatting, strict Clippy, Rust tests, debug build and the current isolated offline Python suites.
- Track each missing assertion and its integration dependency. Passing fixture tests do not establish complete host/runtime, provider, or UI parity.
- Build and measure a macOS release artifact. Compare against the pinned reference only for matched functionality, workload, compiler profile and platform. Do not install or replace the existing Zig nib without separately approved cutover.
- The final cross-platform parity gate remains outstanding. No platform exclusion or slice acceptance is implied by this note.
