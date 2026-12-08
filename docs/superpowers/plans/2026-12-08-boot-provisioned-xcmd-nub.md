# Boot-provisioned x-cmd + nub, tag v0.5.0 for ghcr :latest — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship the Spacebot container image with no baked-in tooling: x-cmd (shell toolbox) and nub (the `nubx` MCP runner) are provisioned at first boot onto the persistent `/data` volume; `src/mcp.rs` gains a PATH prepend so `nubx` resolves for MCP stdio servers regardless of the image PATH; tag `v0.5.0` publishes `ghcr.io/pyoif/spacebot:latest` — no workflow file changes.

**Architecture:** The runtime image drops its build-time nub install and gains `ENV HOME=/data/home` (wolfi-base sets no HOME). `docker-entrypoint.sh` gains an idempotent, non-fatal first-boot chain — x-cmd (official installer → `$HOME/.x-cmd.root`) → mise (official installer → `$HOME/.local/bin`, since x-cmd's catalog lacks mise) → nub via mise's registry (`mise use -g nub@latest`, symlinked into `$SPACEBOT_DIR/tools/bin`) — then exports the PATHs before `exec`. `src/mcp.rs` mirrors the sandbox's PATH construction (`src/sandbox.rs:461-471`) for MCP stdio children, prepending `{instance_root}/tools/bin` via `Config::default_instance_dir()`. The existing Release workflow, triggered by a `v*` tag, builds both arches and stamps `:latest`.

**Tech Stack:** POSIX sh (entrypoint), Dockerfile (wolfi runtime stage), git-over-SSH, GitHub Actions (existing, unmodified), GHCR.

**Spec:** `docs/superpowers/specs/2026-12-08-dockerfile-xcmd-latest-design.md`

## Global Constraints

- No changes to anything under `.github/` (user decision: "without touching the actions").
- All persistent state under `/data`; tool installs must be idempotent (skip when the target binary exists) and non-fatal on failure (container still starts; retry next boot).
- Tag must be exactly `v0.5.0` — `verify-version` compares it against `Cargo.toml` `version = "0.5.0"` (exact match required).
- Entry order on PATH: `/data/tools/bin` first (matches `docs/design-docs/secret-store.md:30`), then `$HOME/.x-cmd.root/bin`.
- Entry `exec "$@"` must remain the final line of the entrypoint.

## Review Focus

1. `set -e` + installer pipeline failure: `curl | bash` failing inside an `if` condition must NOT kill the entrypoint — expect a warning line on stderr and a started container. Pinned by Task 2 Step 3 (construct) and Task 2 Step 4 (`sh -n` + manual read).
2. Missing network at first boot: both installs warn and skip; second boot retries only the missing tool (marker = target binary's `-x` check). Pinned by Task 2 Step 3.
3. HOME determinism: wolfi-base ships no `HOME`; without `ENV HOME=/data/home` the x-cmd root would land at `/.x-cmd.root`. Pinned by Task 1 Step 3 (grep the built file).
4. PATH precedence: `/data/tools/bin` before system dirs so nubx and durable tools win; x-cmd bin after tools bin. Pinned by Task 2 Step 3 (export order).
5. Tag/Cargo version mismatch: tag anything other than `v0.5.0` and `verify-version` fails the run before docker builds. Pinned by Task 3 Step 3 (read Cargo.toml before tagging).

---

### Task 1: Dockerfile — remove nub, add persistent HOME

**Files:**
- Modify: `Dockerfile:87-99` (tooling comment block), `Dockerfile:147-160` (nub install block), `Dockerfile:166-168` (env area)

**Interfaces:**
- Consumes: nothing (standalone file edit)
- Produces: runtime image with `HOME=/data/home`; no `NUB_*` envs; entrypoint (Task 2) becomes the only provisioning path

- [ ] **Step 1: Replace the tooling comment block (lines 87-99)**

Replace the whole comment block starting `# Node tooling comes from `nub` …` through `# Bash is present for scripts with a bash shebang.` with:

```dockerfile
# Shell tooling is NOT baked into the image. On first boot the entrypoint
# provisions onto the persistent /data volume:
#   x-cmd (https://x-cmd.com) -> $HOME/.x-cmd.root  (shell toolbox, main process)
#   nub   (https://nubjs.com)  -> /data/tools/bin   (version manager + `nubx`
#   runner used to launch stdio MCP servers from git specs, e.g.
#   command = "nubx", args = ["-y", "github:pyoif/browsee"])
# /data is the only persistent mount; tools outside it are ephemeral.
# HOME is redirected to /data/home so tool configs and caches (x-cmd state,
# nub's JIT node cache at ~/.cache/nub, gh, git) persist with the volume.
# git is present for servers that shell out to it when resolving git specs.
# xvfb + xorg-server let headed browsers (patchright/Chrome, camoufox) run under
# a virtual display inside the container -- no headless fallback, which is
# fingerprintable. gtk-3 is the toolkit Chrome links against on Linux.
# Bash is present for scripts with a bash shebang and the entrypoint installers.
```

- [ ] **Step 2: Delete the nub install block (lines 147-160)**

Remove from `# Install nub (version manager + `nubx` runner) …` through `ENV PATH="/usr/local/nub/bin:${PATH}"` inclusive. The `COPY --from=builder` line that follows stays.

- [ ] **Step 3: Add persistent HOME with the other runtime envs**

Immediately before `ENV SPACEBOT_DIR=/data` add:

```dockerfile
# Persistent HOME: wolfi-base sets no HOME; tool configs and caches (x-cmd,
# nub's JIT node cache, gh, git) must live on the /data volume.
ENV HOME=/data/home
```

- [ ] **Step 4: Verify no nub/NUB references remain**

Run: `grep -n -i "nub" Dockerfile` (expect only the two comment lines about nub inside the new tooling block) and `grep -n "HOME" Dockerfile` (expect the new ENV block).
Expected: no `NUB_INSTALL_DIR`, no `nubjs.com` installer RUN, no `/usr/local/nub`.

- [ ] **Step 5: Commit**

```bash
git add Dockerfile
git commit -m "docker: drop baked-in nub; persistent HOME=/data/home for boot-provisioned tooling"
```

### Task 2: Entrypoint — first-boot provisioning of x-cmd and nub

**Files:**
- Modify: `docker-entrypoint.sh` (insert block after the config.toml `fi` at line 100, before `exec "$@"` at line 102)

**Interfaces:**
- Consumes: `ENV HOME=/data/home`, `ENV SPACEBOT_DIR=/data`, `ENV SPACEBOT_DEPLOYMENT=docker` from the image (Task 1); `mkdir -p "$SPACEBOT_DIR/tools/bin"` already at entrypoint line 5
- Produces: on PATH for the main process and spawned MCP servers: `/data/tools/bin` (nub, nubx) and `$HOME/.x-cmd.root/bin` (x, x-cmd)

- [ ] **Step 1: Insert the provisioning block before `exec "$@"`**

Exact block to insert (POSIX sh; `set -e` is active — installs are inside `if` conditions so their failure cannot abort the script). Chain is x-cmd → mise → nub: mise installs via x-cmd's install module (`x install --best mise`, documented for CI/scripts; it executes the best underlying recipe — eget/curl|sh per the x-cmd/install recipe), with a direct mise.run fallback; nub then installs through mise's registry:

```sh
# ---- First-boot tool provisioning (persistent /data) ----
# /data is the only persistent mount: everything outside it is ephemeral.
# Chain: x-cmd -> mise (via `x install --best`) -> nub (via mise's registry).
# Already-installed tools are upgraded on every boot; install/upgrade failures
# are non-fatal (warning only) so the container always starts.
mkdir -p "$HOME"

if [ ! -x "$HOME/.x-cmd.root/bin/x-cmd" ]; then
    echo "Provisioning x-cmd into $HOME/.x-cmd.root ..."
    if curl -fsSL https://get.x-cmd.com | bash; then
        echo "x-cmd installed"
    else
        echo "WARNING: x-cmd install failed (no network?); will retry next boot" >&2
    fi
fi
export PATH="$HOME/.x-cmd.root/bin:$PATH"
# Load x-cmd into this shell so the `x` command is usable non-interactively.
if [ -r "$HOME/.x-cmd.root/X" ]; then
    . "$HOME/.x-cmd.root/X"
fi

if ! command -v mise >/dev/null 2>&1 && [ ! -x "$HOME/.local/bin/mise" ]; then
    echo "Provisioning mise via x-cmd ..."
    if x install --best mise; then
        echo "mise installed"
    else
        echo "WARNING: x install mise failed; falling back to mise.run" >&2
        if curl -fsSL https://mise.run | sh; then
            echo "mise installed (fallback)"
        else
            echo "WARNING: mise install failed (no network?); will retry next boot" >&2
        fi
    fi
fi
export PATH="$HOME/.local/bin:$PATH"

if [ ! -x "$SPACEBOT_DIR/tools/bin/nub" ]; then
    echo "Provisioning nub via mise into $SPACEBOT_DIR/tools/bin ..."
    if mise use -g nub@latest \
        && nub_dir="$(dirname "$(mise which nub)")" \
        && ln -sf "$nub_dir"/nub* "$SPACEBOT_DIR/tools/bin/"; then
        echo "nub installed"
    else
        echo "WARNING: nub install failed (no network?); will retry next boot" >&2
    fi
fi
export PATH="$SPACEBOT_DIR/tools/bin:$PATH"

exec "$@"
```

> **Later revision (2026-12-08):** the implemented block upgrades tools that are already installed on every boot (`x upgrade`, `mise self-update`, `mise use -g nub@latest`); see the final `docker-entrypoint.sh` in the tree. The block above is the original first-boot-only version.

- [ ] **Step 2: Syntax-check**

Run: `sh -n docker-entrypoint.sh` (fallback: `bash -n docker-entrypoint.sh`)
Expected: exit 0, no output.

- [ ] **Step 3: Verify the constructs by reading the diff**

Confirm: both installs are the condition of an `if` (set -e cannot trip); marker checks are `[ ! -x … ]` on the exact binaries (`$HOME/.x-cmd.root/bin/x-cmd`, `$SPACEBOT_DIR/tools/bin/nub`); `export PATH` puts tools bin first; `exec "$@"` is still the last line.

- [ ] **Step 4: Commit**

```bash
git add docker-entrypoint.sh
git commit -m "docker: provision x-cmd and nub onto persistent /data at first boot"
```

### Task 3: `src/mcp.rs` — prepend persistent tools bin to MCP child PATH

**Files:**
- Modify: `src/mcp.rs:609-618` (stdio spawn env)
- Modify: `src/mcp.rs` (helper alongside `interpolate_env_placeholders`, ~line 1104; tests in the existing `mod tests` ~line 1192)

**Interfaces:**
- Consumes: `crate::config::Config::default_instance_dir()` (`src/config/load.rs:458`) — `$SPACEBOT_DIR` or `~/.spacebot`; Task 2 provisions nub into `{root}/tools/bin`
- Produces: `fn mcp_child_path(existing: Option<&std::ffi::OsStr>) -> String` — PATH with `{instance_root}/tools/bin` first, original entries preserved, falls back to the original string when `join_paths` rejects entries. Mirrors `src/sandbox.rs:461-471`.

- [ ] **Step 1: Write the failing tests first**

Ruling (environment): this machine has no `cargo`/`just`, so tests cannot run locally. `ci.yml` runs `cargo check --all-targets`, `clippy`, `fmt --check` and `cargo test --lib` on every push to main — CI is this task's test cycle. Write both tests in the existing `mod tests`:

```rust
#[test]
fn mcp_child_path_prepends_instance_tools_bin() {
    let existing = std::env::join_paths([
        std::path::PathBuf::from("/usr/bin"),
        std::path::PathBuf::from("/bin"),
    ])
    .unwrap();
    let joined = mcp_child_path(Some(existing.as_os_str()));
    let mut parts = std::env::split_paths(&joined);
    let first = parts.next().expect("tools bin entry");
    assert_eq!(first.file_name().expect("file name"), "bin");
    assert_eq!(
        first
            .parent()
            .expect("parent")
            .file_name()
            .expect("parent name"),
        "tools"
    );
    assert!(
        parts.any(|part| part == std::path::PathBuf::from("/usr/bin")),
        "original PATH entries must be preserved after the prepend"
    );
}

#[test]
fn mcp_child_path_without_main_path_is_tools_bin_only() {
    let joined = mcp_child_path(None);
    let parts: Vec<_> = std::env::split_paths(&joined).collect();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].file_name().expect("file name"), "bin");
}
```

(Env-free and platform-safe on purpose: no `set_var`, no literal `:` separators.)

- [ ] **Step 2: Implement `mcp_child_path` next to `interpolate_env_placeholders`**

```rust
/// PATH handed to stdio MCP server children: the instance's persistent tools
/// bin dir first (`{instance_root}/tools/bin` — `/data/tools/bin` on hosted
/// docker, `~/.spacebot/tools/bin` locally), then `existing` (the main
/// process PATH).
///
/// The entrypoint provisions durable binaries (nub's `nubx`) into the tools
/// bin at first boot. Sandboxed worker commands get that dir prepended by the
/// sandbox, but MCP children spawn outside the sandbox (waiter-registry
/// exclusion in `connect_session`), so their PATH must include it here.
/// Mirrors the sandbox's PATH construction.
fn mcp_child_path(existing: Option<&std::ffi::OsStr>) -> String {
    let tools_bin = crate::config::Config::default_instance_dir().join("tools/bin");
    match existing {
        Some(current) => {
            let mut paths = std::env::split_paths(current).collect::<Vec<_>>();
            paths.insert(0, tools_bin);
            std::env::join_paths(paths)
                .unwrap_or_else(|_| current.to_os_string())
                .to_string_lossy()
                .into_owned()
        }
        None => tools_bin.to_string_lossy().into_owned(),
    }
}
```

- [ ] **Step 3: Replace the spawn-site PATH block**

Replace the `if let Ok(path) = std::env::var("PATH") { … }` block with:

```rust
                // Keep PATH so stdio servers launched via shims/shebangs
                // (for example `npx` -> `/usr/bin/env node`) can still
                // resolve their runtime without inheriting unrelated secrets,
                // and prepend the persistent tools bin dir so first-boot
                // provisioned binaries (nub's `nubx`) resolve as well.
                child_command
                    .env("PATH", mcp_child_path(std::env::var_os("PATH").as_deref()));
```

- [ ] **Step 4: Verify the interface in the file**

Run: `grep -n "mcp_child_path" src/mcp.rs`
Expected: 4 hits — 1 doc-block/call site + definition + 2 tests.

- [ ] **Step 5: Commit**

```bash
git add src/mcp.rs
git commit -m "mcp: prepend persistent tools bin to stdio server PATH"
```

### Task 4: Docs, push over SSH, tag v0.5.0, verify release

**Files:**
- Modify: `docs/docker.md` (add section after "Container Behavior")
- Modify: `docs/content/docs/(getting-started)/docker.mdx` only if it mirrors the affected section (check first)
- Modify: `docs/superpowers/specs/2026-12-08-dockerfile-xcmd-latest-design.md`, `docs/superpowers/plans/2026-12-08-boot-provisioned-xcmd-nub.md` (committed with the change)

**Interfaces:**
- Consumes: Tasks 1-2 committed on `main`
- Produces: `ghcr.io/pyoif/spacebot:latest` + `:v0.5.0` on GHCR

- [ ] **Step 1: Add docs section to docs/docker.md**

After the "Container Behavior" section add:

```markdown
## Persistent Tooling

The image ships no build-time tool layer. On first boot the entrypoint provisions a tool chain onto the persistent volume:

1. **x-cmd** (shell toolbox) → `$HOME/.x-cmd.root` (`/data/home/.x-cmd.root`), exported on PATH by the entrypoint.
2. **mise** (tool version manager) → installed **through x-cmd** (`x install --best mise`, the documented non-interactive form; falls back to mise.run), landing on x-cmd's PATH or `$HOME/.local/bin`.
3. **nub** (`nubx` runner for stdio MCP servers) → installed **through mise** (`mise use -g nub@latest`), then symlinked into `/data/tools/bin`, which is on PATH for the main process and sandboxed workers.

On every boot, already-installed tools are upgraded in place: `x upgrade`, `mise self-update`, and `mise use -g nub@latest` (which resolves the newest nub through mise and refreshes the symlinks). A failed install or upgrade logs a warning and does not block startup — it is retried on the next boot. This means every boot makes a network check, so the first boot (which installs everything) takes the longest.
```

- [ ] **Step 2: Check the content docs mirror**

Run: `grep -n "nub\|tool" "docs/content/docs/(getting-started)/docker.mdx"`
If it documents image tooling, apply the same section there; if not, leave it untouched.

- [ ] **Step 3: Confirm tag target version**

Run: `grep -m1 '^version' Cargo.toml`
Expected: `version = "0.5.0"` — tag MUST be `v0.5.0` or `verify-version` fails the release run.

- [ ] **Step 4: Push main over SSH**

```bash
git add docs/
git commit -m "docs: persistent tooling (first-boot x-cmd + nub) in the container image"
git push origin main
```

- [ ] **Step 5: Tag and push the tag (triggers Release)**

```bash
git tag v0.5.0
git push origin v0.5.0
```

- [ ] **Step 6: Watch the run (GitHub API, unauthenticated)**

Fetch `https://api.github.com/repos/pyoif/spacebotX/actions/workflows/release.yml/runs?per_page=3`, take the newest run's id, then `…/runs/{id}/jobs`. Expected: `verify-version` success; both `build-docker` legs success; **`merge-docker` success (not skipped)**; `create-release` success; `update-homebrew` may fail (pre-existing, cosmetic — merge-docker already ran).

- [ ] **Step 7: Verify :latest resolves**

Query GHCR anonymously for `ghcr.io/pyoif/spacebot:latest` manifest. Expected: `200`, OCI image index with `linux/amd64` + `linux/arm64` entries; same for `:v0.5.0`.

- [ ] **Step 8: Hand the user the smoke test**

```
podman pull ghcr.io/pyoif/spacebot:latest
podman run --rm --entrypoint docker-entrypoint.sh ghcr.io/pyoif/spacebot:latest spacebot --version
```
Expected output: "Provisioning x-cmd …", "Provisioning nub …", then the spacebot version. With a mounted volume, the second run prints neither Provisioning line (idempotent skip).
