# Cycletron — release & packaging

How releases are built, signed, and published.

## Prerequisites

- The **strudel-rs** engine is a pinned crates.io dependency and the prebuilt
  audio WASM is committed under `ui/pkg` — a fresh clone builds with no sibling
  checkout and no nightly toolchain.
- Rust stable 1.98.1+ (workspace edition 2024), Node 22+. `wasm-pack` + nightly are needed only to
  rebuild the audio WASM (see README).

## Build (unsigned local)

```bash
# from cycletron/ — cargo tauri build runs npm install + vite build for you.
cargo tauri build
```

Artifacts land under the workspace-root `target/release/bundle/`.

### DevTools while developing

`tauri.conf.json` ships with `"devtools": false` for release safety. For local
debugging, temporarily set `"devtools": true` or inspect via the platform
WebView tools. Do not ship with DevTools enabled.

## Auto-updater

Update manifests are signed with a Tauri updater keypair:

- The **public key** is committed in `src-tauri/tauri.conf.json` →
  `plugins.updater.pubkey`.
- The private key is held offline by the maintainer and provided to CI as the
  secrets `TAURI_SIGNING_PRIVATE_KEY` / `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.
  It is never committed.

Endpoint: `https://github.com/nukleas/cycletron/releases/latest/download/latest.json`
(served from the latest published GitHub release).

## Cutting a release

`.github/workflows/release.yml` runs on a `v*` tag and produces a **draft**
release with signed bundles + `latest.json`, across three platforms. It is
deliberately not a prerelease: GitHub's `releases/latest` (the updater endpoint,
and the AppImage's embedded zsync update info) skips prereleases.

| Platform | Artifact | Signing |
|----------|----------|---------|
| macOS | universal `.dmg` + `.app` | Developer ID + notarized (app **and** dmg) |
| Linux | `.AppImage`, `.deb` (plus `.rpm` on stable `X.Y.Z` tags) | unsigned (n/a) |
| Windows | NSIS `.exe` | Azure Artifact Signing (`eas-codesigning` / `eas-public-trust`) when active; unsigned fallback otherwise |

macOS signing/notarization runs only for the maintainer: the signing
certificate lives in a `release` environment restricted to `v*` tags, and the
remaining Apple credentials are repo secrets. Windows Authenticode signing uses
Azure Artifact Signing via `src-tauri/tauri.windows-signing.conf.json` and
`AZURE_CLIENT_ID` / `AZURE_TENANT_ID` / `AZURE_CLIENT_SECRET` repo secrets
(smoke-testable in ~25 seconds via `gh workflow run verify-codesign.yml`). Forks
without these secrets still produce unsigned builds.

Nothing is public until the draft is reviewed on GitHub and **published**.

Release notes live in `CHANGELOG.md`, which the app bundles for What's New.
Add to `## Unreleased` as changes land. To cut a release, from a clean master
level with origin and with CI green:

```bash
scripts/cut-release.sh            # next alpha after the latest tag
scripts/cut-release.sh 0.1.0-beta.1
git push origin master v0.1.0-alpha.26
```

The script renames the Unreleased notes to `## <version> (<date>)`, starts a
new empty `Unreleased`, commits, and tags `v<version>`. It pushes nothing; the
push starts the release workflow. The heading must be the tag without the `v`:
the workflow stamps that version into the build, and What's New looks it up by
that exact string.

The workflow fails before building if that section is missing or empty.
Otherwise it becomes the draft's notes, with `.github/release-footer.md` (AGPL,
AI key, Play first, dialect) appended, and the `notes` in `latest.json`, which
the update prompt shows before installing.

Publish with `gh release edit <tag> --draft=false --prerelease=false --latest`.
To fix the notes, edit `CHANGELOG.md` and retag: editing the draft changes
GitHub only, not the app's What's New or `latest.json`.

### Linux AppImage extras

The `fix-appimage` job repacks the Tauri AppImage (it strips bundled Wayland
libs, normalizes file modes so other users can read it, and embeds
`gh-releases-zsync` update info). It uploads the matching `.zsync`, so
AppImageUpdate can update an installed AppImage.

The AppImage ships AppStream metadata from
`src-tauri/linux/com.nukleas.cycletron.metainfo.xml`. The
[AppImage catalog](https://appimage.github.io/Cycletron/) page takes its
description and screenshots from it. The screenshots are URLs into
`docs/media/screenshots/` on `master`, so keep those files in place, and
validate edits with `appstreamcli validate`.

## Privacy (user-facing copy)

> Prompts and pattern text go to the AI provider you choose. API keys stay in
> the local secrets store (keychain in release builds). Logs and agent stats remain on this machine.

## Legal

- Application license: **AGPL-3.0-or-later** (`LICENSE`).
- Pattern engine: strudel-rs (separate project; credit in About).
- Bundled audio: all CC0 / MIT / public-domain — per-bank provenance in
  `ATTRIBUTION.md`, license texts in `licenses/`.
