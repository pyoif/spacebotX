# Design: Boot-provisioned x-cmd + nub on /data, tagged release for ghcr :latest

Date: 2026-12-08
Status: approved (approach chosen by user: "Both on /data at boot")

## Intent

- Spacebot's container gets **x-cmd** (shell toolbox) and keeps **nub** (the `nubx` MCP runner), both **provisioned on first boot into the persistent `/data` volume** — nothing tool-related is baked into the image anymore.
- `ghcr.io/pyoif/spacebot:latest` must come into existence. Done by **tagging `v0.5.0` and pushing it** — the existing Release workflow works on `v*` tags (verified: on tag runs `verify-version` succeeds, so `merge-docker` is not skipped and it stamps `:latest` + the version tag). **No workflow file changes.**
- Everything pushed to `origin` over SSH (`git@github.com:pyoif/spacebotX`).

## Ground truth established during recon

- `/data` is the only persistent mount. `docker-entrypoint.sh` already creates `$SPACEBOT_DIR/tools/bin`; `src/sandbox.rs` prepends `/data/tools/bin` to PATH for sandboxed worker commands, and bind-mounts only `/data/tools/bin` (not all of `/data`) plus read-only system roots into bubblewrap.
- wolfi-base image sets **no `HOME` env var** (verified via registry config: `PATH` and `SSL_CERT_FILE` only). `HOME` must be set explicitly.
- x-cmd's installer hardcodes install root `$HOME/.x-cmd.root`; version selectable via `___X_CMD_TOINSTALL_VERSION` (default `latest`). Its piped form (`curl … | bash`) is non-interactive and does not spawn a child shell when stdin is non-interactive (verified in the script source).
- nub is **not** in x-cmd's package catalog (hub.x-cmd.com 404). The nub installer places binaries in `$NUB_INSTALL_DIR/bin` (proven by the current Dockerfile: `NUB_INSTALL_DIR=/usr/local/nub` → `/usr/local/nub/bin/nub`). nub's node runtime JIT-extracts to `~/.cache/nub` at first use.
- The Release workflow's `merge-docker` job tags `IMAGE:<version>` + `IMAGE:latest`; `build-docker` pushes `build-linux-{amd64,arm64}`. All 35 fork runs were dispatches (no `v*` tags ever pushed), which is why `:latest` never existed.

## Decisions

0. **Install chain (user decision): x-cmd → mise → nub.** Verified facts that shape it: (a) x-cmd's **pkg catalog** does not list mise, but mise installs through x-cmd's **install module** — `x install --best mise` is the documented non-interactive form for CI/scripts, executing the best underlying recipe from `x-cmd/install` (`eget`, `curl|sh` → mise.run, `cargo`, `npm`, …), with a direct `curl -fsSL https://mise.run | sh` fallback; the `x` command requires sourcing `~/.x-cmd.root/X` in the script shell; (b) mise **does** carry nub in its registry (`github:nubjs/nub`, `npm:@nubjs/nub`; releases ship `nub-linux-{x64,arm64}[-musl].tar.gz`, latest v0.11.4), so nub is installed **through mise** (`mise use -g nub@latest`), then symlinked into `/data/tools/bin`. Bonus: with `HOME=/data/home`, mise's global config/data and nub's JIT node cache (`~/.cache/nub`) persist on the volume.
1. **Tool provisioning moves to first boot** (user decision; trade-offs shown: image-baked = no boot network need + versioned with image; /data-boot = survives image changes but needs network on first boot and can go stale). Consequences:
   - Entrypoint provisions x-cmd into `$HOME/.x-cmd.root`, mise into `$HOME/.local/bin`, and nub via mise with symlinks into `$SPACEBOT_DIR/tools/bin` — installs missing tools and **upgrades installed ones on every boot** (`x upgrade`, `mise self-update`, `mise use -g nub@latest`), non-fatally (warning on failure, retried next boot).
   - `ENV HOME=/data/home` in the runtime stage: makes `$HOME` deterministic (wolfi sets none) and puts tool configs/caches (x-cmd state, mise data, nub's `~/.cache/nub`, gh, git) on the persistent volume — consistent with "permanent storage in /data".
   - PATH wiring: entrypoint exports `$HOME/.x-cmd.root/bin`, then `$HOME/.local/bin`, then `/data/tools/bin` first (matches the documented worker PATH in `docs/design-docs/secret-store.md`), before `exec`.
2. **x-cmd is not used to install nub** (no catalog entry); the entrypoint provisions nub directly with nub's official installer. Same first-boot outcome the user asked for.
3. **Known limitation (accepted):** `x` is not usable inside bubblewrap-sandboxed worker shells — the sandbox mounts only `/data/tools/bin` (read-only), and x-cmd's module tree lives outside it. Workers install durable tools into `/data/tools/bin` per the existing convention. x-cmd serves the main process and unsandboxed contexts.
4. **MCP children get the persistent tools bin on PATH (change, in scope):** stdio MCP servers are spawned via rmcp's `TokioChildProcess` with `env_clear()`, keeping only `PATH` (copied from the main process) plus user-configured env (`src/mcp.rs:609-618`). The sandbox's `tools/bin` prepend does not apply to them, so after the image PATH entry is removed, `command = "nubx"` would not resolve. Fix: `mcp.rs` gains `mcp_child_path(existing)`, mirroring the sandbox's PATH construction (`src/sandbox.rs:461-471`), which prepends `{instance_root}/tools/bin` (via `Config::default_instance_dir()` → `/data/tools/bin` hosted/docker, `~/.spacebot/tools/bin` locally) before the main process PATH. The entrypoint's PATH export stays as redundancy for `docker exec` / unsandboxed main-process spawns. Pre-existing quirk (out of scope): MCP children still receive no `HOME` (env_clear keeps only PATH + configured env), so `nubx`'s `~/.cache/nub` cache runs with HOME unset; making it persistent would mean adding `HOME` to the keep-list in `src/mcp.rs`.
4. **No changes to `.github/workflows/`** (user decision). `update-homebrew` may fail on tag runs (fork lacks `HOMEBREW_TAP_TOKEN`); pre-existing, cosmetic, does not affect `:latest` (merge-docker runs before it).

## Changes

- `Dockerfile` (runtime stage): remove the nub install block (`ENV NUB_*`, installer RUN, PATH); rewrite the tooling comment block; add `ENV HOME=/data/home`.
- `docker-entrypoint.sh`: first-boot provisioning block before `exec "$@"`.
- `docs/docker.md`: short "Persistent tooling" note (first-boot provisioning, locations, retry semantics).
- Design doc + plan under `docs/superpowers/`.

## Verification

- `sh -n docker-entrypoint.sh` locally (syntax).
- Push `main`, tag `v0.5.0` (matches `Cargo.toml` version 0.5.0, required by `verify-version`), push tag over SSH.
- Watch the Release run via the GitHub API: `merge-docker` runs and succeeds.
- Verify via registry API: `ghcr.io/pyoif/spacebot:latest` and `:v0.5.0` resolve as multi-arch indexes.
- User-side smoke: `podman pull ghcr.io/pyoif/spacebot:latest`, then first boot provisions tools (log lines "Provisioning x-cmd/nub …"); note first boot needs network and adds a few seconds.
- The entrypoint provisioning itself cannot be executed in CI (image build does not run the entrypoint); correctness rests on syntax check + conservative shell constructs. User smoke test confirms.
