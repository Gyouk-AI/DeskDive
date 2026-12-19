# DeskDive Governance

DeskDive is currently maintained by its creator on a primary Linux X11 workstation. The project uses **focused direct PRs for narrow fixes, design-first alignment for major changes, and a strict merge bar**: bug fixes, tests, and docs can be opened directly, while new backends, core trait changes, safety-gate changes, cross-platform refactors, and large features require an aligned Issue or Discussion first. Merge standards for local safety gates, the ~13-18 MB single-binary footprint, `MIT OR Apache-2.0` licensing, and automated and real-hardware verification stay strict.

## Where collaborators help most

Because one workstation cannot cover every desktop stack, real-hardware help and code review are especially valuable in these areas:

- **macOS**: ScreenCaptureKit multi-display capture, Retina / HiDPI HUD scaling, and Accessibility or input handling on macOS 14+.
- **Linux Wayland**: Hyprland, KDE Plasma, GNOME / portal capture, `wlr-layer-shell` HUD surfaces, and Wayland input backends (`--features wayland`).
- **Windows**: Multi-monitor DPI and active-monitor capture, WASAPI audio and headset microphones, Win32 input injection, and `deskdive doctor` checks.
- **Model routing and local inference**: OpenAI-compatible and Responses adapters, Ollama and local vision/motor pipelines, and real-world latency or protocol testing.

## Testing and reviews count as core contributions

Checking out an open PR on your own machine, running `deskdive doctor --json` and desktop checks, and posting concrete before/after observations in the PR thread is just as valuable as writing Rust code. Verified real-hardware reports directly unblock merges across macOS, Wayland compositors, and multi-monitor Windows setups.

## Contributor roles

### Triage Collaborator

Granted via GitHub's native `Triage` repository role:

- **Scope**: Label issues and PRs, help reproduce bug reports, close clear duplicates, and review or test open PRs. Does not grant push access to `main`, merge permissions, or access to release secrets.
- **Path**: Open to contributors with 2+ well-verified merged PRs or consistent, high-signal hardware testing and code reviews.

### Platform Maintainer

- **Scope**: Helps review, test, and guide PRs in a dedicated platform or subsystem area (such as macOS, Wayland/KDE/Hyprland, or Windows) after collaborating smoothly over a few weeks.
- **Safeguards**: `main` stays protected by required cross-platform CI checks and review rules. Release publishing, release credentials, core safety invariants (local `Confirm` gate and physical takeover), licensing, and final roadmap decisions remain with the repository owner.

## How to get involved

Leave a short note in [GitHub Discussions](https://github.com/lymvista/DeskDive/discussions), mention your platform setup and interest directly in an issue or PR comment, or message `lymvista` on X at [@ylfogo](https://x.com/ylfogo).
