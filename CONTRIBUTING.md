# Contributing

Issues are welcome. Pull requests are by invitation: open an issue first, and a maintainer will ask for a PR
when one fits.

## Where development happens

Primary development runs on a local anvil, with [drover](https://github.com/jirathip-dev/drover) driving the
agents that work the issues: branches, pull requests, checks and merges all live there first.
[GitHub](https://github.com/jirathip-dev/anvil) is the public mirror and the release channel: `staging` and
`main` are mirrored to it (leak-scanned by `anvil mirror`), and its release workflow publishes the binaries that
`anvil self-update` installs. Issues opened on GitHub are read and carried over.
The [workflow page](docs/workflow.md) shows every step in a diagram.

## Run the gates locally

```sh
./.gatekeeper/run check
```

It runs every gate through the pinned [gatekeeper](https://github.com/jirathip-dev/gatekeeper), which fetches
itself (checked against the sha256 in `.gatekeeper/config.toml`) and its tools: the core and rust packs (fmt,
clippy with the banned APIs, tests, cargo-deny, the layer check in `.drover/arch.toml`, hygiene, actionlint). One
gate runs alone with `--gate`, e.g. `./.gatekeeper/run check --gate rust/clippy`; `./.gatekeeper/run list` lists
them. The toolchain is the one pinned in `rust-toolchain.toml`. A merge into a protected branch needs the
`gatekeeper` check to pass on the PR's head.

## Milestone releases

Every promotion to `main` is released as `build-<sha7>`. The owner also picks milestones to release as `v0.x.y`:

1. In a pull request, set `version` in `Cargo.toml`, refresh `Cargo.lock`, and move the `## [Unreleased]` entries of
   [CHANGELOG.md](CHANGELOG.md) under `## [0.x.y] - YYYY-MM-DD`. That section becomes the release notes.
2. Promote it to `main` and mirror `main` to GitHub.
3. Tag that commit `v0.x.y` and push the tag to GitHub.

The release workflow refuses a tag that is not on `main`, does not match the crate version or has no changelog section.

## macOS signing

For `build-<sha7>` and `v0.x.y` releases, `scripts/release-sign.sh` signs the macOS binary with the owner's Developer ID
Application certificate, notarizes it and verifies the result before `SHA256SUMS` is made. `build-staging-<sha7>`
prereleases stay unsigned. The signing step reads five GitHub Actions secrets, which this repository must be given:

| Name | What |
|---|---|
| `MACOS_CERT_P12` | the Developer ID Application certificate and key, a base64 `.p12` |
| `MACOS_CERT_PASSWORD` | that file's password |
| `ASC_API_KEY_P8` | the App Store Connect API key, a base64 `.p8` |
| `ASC_API_KEY_ID` | its key id |
| `ASC_API_ISSUER_ID` | its issuer id |

If a secret is missing, or signing or notarizing fails, nothing is published and `anvil self-update` keeps the installed
version. Fix the cause and re-run the failed jobs of that run.

## Pull requests

- Only when invited (see above). Open the PR against `staging`; `main` is reached by promotion.
- New behaviour comes with a test that fails without it.
- No `unsafe`, `unwrap`, `expect`, `panic!`, `todo!`, `unimplemented!`, `dbg!`, `as` conversions or unchecked
  indexing in production code; clippy enforces it.
- Keep the layers: `core` uses nothing of ours, `server` uses `core`, `cli` uses both.
- Placeholders only in docs, tests and fixtures (`example.com`, `127.0.0.1`, `/home/user`): no real names,
  hostnames, tokens or keys.
- Note user-visible changes under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md).

By contributing you agree your work is dual-licensed under MIT OR Apache-2.0.
