# Architectural Governance Progress Log

**Branch**: `refactor/architectural-governance`  
**Worktree**: `.worktrees/arch-governance`  
**Base Commit**: `30b9bcc` (`chore/repo-hygiene`)

---

## Behavioral Baseline (`30b9bcc`)
- `cargo fmt --all --check`: PASS
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: PASS
- `cargo test --workspace --locked`: PASS (`390` unit tests + `1` doctest passed, `0` failed)
- `cargo run -p corpus-check --locked`: PASS (all curated patterns + recipes + `ui/songs/` + `engine-contract` clean)
- `ui`: `npx tsc --noEmit`: PASS
- `ui`: `npm run lint` (`oxlint --deny-warnings`): PASS
- `ui`: Node unit tests (`viz`, `show`, `section-song`, `scheduler`, `osc-out`, `editor-assist`): PASS (`65/65`)
- `ui`: `npm run build` (`vite build`): PASS

---

## Completed Rounds

### Round 1 — Governance Baseline, Architecture Map, ADRs & Task Pool
- **Scope**: Mapped all 8 Rust domain crates, `src-tauri`, 8 CLI tools, `ui/`, `packages/viz-sdk`, `site/`, and `.github/workflows/`.
- **Deliverables**:
  - `docs/architecture/ARCHITECTURE_MAP.md`
  - `docs/architecture/ADR.md`
  - `docs/architecture/TASK_POOL.md`
  - `docs/architecture/PROGRESS.md`
