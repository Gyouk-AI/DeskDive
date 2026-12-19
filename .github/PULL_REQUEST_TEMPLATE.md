## Related Issue (optional)

<!-- Direct PRs are welcome for narrow bug fixes, localized platform bug fixes, small adapter fixes, tests, and docs. -->
<!-- For new backends, core trait changes, safety-gate changes, cross-platform refactors, large features, or heavy dependencies, link the aligned Issue or Discussion first (e.g., Fixes #123). -->
Issue: 

## Summary

<!-- What changed and why? Keep each PR focused on a single concern. -->

## Verification

- **Real hardware / repro** (OS, display/compositor, before vs. after result):
- **Automated checks** (`cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`):
- **Unverified** (anything you could not test on your machine):

## AI Assistance

<!-- AI-assisted and AI-written code is welcome. Write "None", or briefly note the tool/model used and what was tested. -->

## Checklist

- [ ] Change stays focused on a single concern (and links an aligned Issue/Discussion for major changes), reuses existing trait hooks where available, keeps safety/confirmation defaults fail-closed, and notes any core trait, IPC compatibility, docs/disclosure, or new-dependency trade-offs (including binary-size impact) above.
- [ ] Automated checks (`fmt`, `clippy`, `test`) and relevant reproduction or real-hardware verification passed before opening this PR.
- [ ] If AI tools were used, I noted the tool/model and what was tested above.
- [ ] Diff contains no secrets, unrelated formatting/refactors, or license-incompatible dependencies (`MIT OR Apache-2.0`).
