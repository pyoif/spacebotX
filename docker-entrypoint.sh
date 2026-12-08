#!/bin/sh
set -e

mkdir -p "$SPACEBOT_DIR"
mkdir -p "$SPACEBOT_DIR/tools/bin"

# Generate config.toml from environment variables when no config file exists.
# Once a config.toml is present on the volume, this is skipped entirely.
if [ ! -f "$SPACEBOT_DIR/config.toml" ]; then
    cat > "$SPACEBOT_DIR/config.toml" <<EOF
[api]
bind = "::"

[llm]
anthropic_key = "env:ANTHROPIC_API_KEY"
openai_key = "env:OPENAI_API_KEY"
openrouter_key = "env:OPENROUTER_API_KEY"
EOF

    # Discord adapter
    if [ -n "$DISCORD_BOT_TOKEN" ]; then
        cat >> "$SPACEBOT_DIR/config.toml" <<EOF

[messaging.discord]
enabled = true
token = "env:DISCORD_BOT_TOKEN"
EOF
        if [ -n "$DISCORD_DM_ALLOWED_USERS" ]; then
            # Comma-separated user IDs -> TOML array
            DM_ARRAY=$(echo "$DISCORD_DM_ALLOWED_USERS" | sed 's/[[:space:]]//g' | sed 's/,/", "/g')
            cat >> "$SPACEBOT_DIR/config.toml" <<EOF
dm_allowed_users = ["$DM_ARRAY"]
EOF
        fi
    fi

    # Telegram adapter
    if [ -n "$TELEGRAM_BOT_TOKEN" ]; then
        cat >> "$SPACEBOT_DIR/config.toml" <<EOF

[messaging.telegram]
enabled = true
token = "env:TELEGRAM_BOT_TOKEN"
EOF
    fi

    # Webhook adapter
    if [ -n "$WEBHOOK_ENABLED" ]; then
        cat >> "$SPACEBOT_DIR/config.toml" <<EOF

[messaging.webhook]
enabled = true
bind = "0.0.0.0"
EOF
    fi

    # Default agent
    cat >> "$SPACEBOT_DIR/config.toml" <<EOF

[[agents]]
id = "main"
default = true
EOF

    # Discord binding
    if [ -n "$DISCORD_GUILD_ID" ]; then
        cat >> "$SPACEBOT_DIR/config.toml" <<EOF

[[bindings]]
agent_id = "main"
channel = "discord"
guild_id = "$DISCORD_GUILD_ID"
EOF
        if [ -n "$DISCORD_CHANNEL_IDS" ]; then
            CH_ARRAY=$(echo "$DISCORD_CHANNEL_IDS" | sed 's/[[:space:]]//g' | sed 's/,/", "/g')
            cat >> "$SPACEBOT_DIR/config.toml" <<EOF
channel_ids = ["$CH_ARRAY"]
EOF
        fi
        if [ -n "$DISCORD_DM_ALLOWED_USERS" ]; then
            DM_ARRAY=$(echo "$DISCORD_DM_ALLOWED_USERS" | sed 's/[[:space:]]//g' | sed 's/,/", "/g')
            cat >> "$SPACEBOT_DIR/config.toml" <<EOF
dm_allowed_users = ["$DM_ARRAY"]
EOF
        fi
    fi

    # Telegram binding
    if [ -n "$TELEGRAM_CHAT_ID" ]; then
        cat >> "$SPACEBOT_DIR/config.toml" <<EOF

[[bindings]]
agent_id = "main"
channel = "telegram"
chat_id = "$TELEGRAM_CHAT_ID"
EOF
    fi

    echo "Generated config.toml from environment variables"
fi

# ---- Tool provisioning + upgrades (persistent /data) ----
# /data is the only persistent mount: everything outside it is ephemeral.
# Chain: x-cmd -> mise (via `x install --best`) -> nub (via mise's registry).
# Already-installed tools are upgraded on every boot; install/upgrade failures
# are non-fatal (warning only) so the container always starts.
mkdir -p "$HOME"

if [ -x "$HOME/.x-cmd.root/bin/x-cmd" ]; then
    echo "Upgrading x-cmd ..."
    if [ -r "$HOME/.x-cmd.root/X" ]; then
        . "$HOME/.x-cmd.root/X"
    fi
    if x upgrade; then
        echo "x-cmd upgraded"
    else
        echo "WARNING: x-cmd upgrade failed; continuing" >&2
    fi
else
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

if command -v mise >/dev/null 2>&1 || [ -x "$HOME/.local/bin/mise" ]; then
    echo "Upgrading mise ..."
    if mise self-update; then
        echo "mise upgraded"
    else
        echo "WARNING: mise self-update failed; continuing" >&2
    fi
else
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

if [ -x "$SPACEBOT_DIR/tools/bin/nub" ]; then
    echo "Upgrading nub via mise ..."
else
    echo "Provisioning nub via mise into $SPACEBOT_DIR/tools/bin ..."
fi
if mise use -g nub@latest \
    && nub_dir="$(dirname "$(mise which nub)")" \
    && ln -sf "$nub_dir"/nub* "$SPACEBOT_DIR/tools/bin/"; then
    echo "nub ready"
else
    echo "WARNING: nub install/upgrade failed (no network?); will retry next boot" >&2
fi
export PATH="$SPACEBOT_DIR/tools/bin:$PATH"

exec "$@"
