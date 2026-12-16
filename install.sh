#!/bin/sh
# Builds Teams Agent and installs it for the current user.
set -eu
cd "$(dirname "$0")"
cargo build --release --locked
install -Dm755 target/release/teams-agent "$HOME/.local/bin/teams-agent"
install -Dm644 packaging/teams-agent.service "$HOME/.config/systemd/user/teams-agent.service"
install -Dm644 packaging/teams-agent.svg "$HOME/.local/share/icons/hicolor/scalable/apps/teams-agent.svg"
# The launcher does not depend on ~/.local/bin being in the PATH of the desktop.
mkdir -p "$HOME/.local/share/applications"
sed "s|^Exec=teams-agent|Exec=$HOME/.local/bin/teams-agent|; s|^TryExec=teams-agent|TryExec=$HOME/.local/bin/teams-agent|" \
  packaging/teams-agent.desktop > "$HOME/.local/share/applications/teams-agent.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database -q "$HOME/.local/share/applications" || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t "$HOME/.local/share/icons/hicolor" || true
systemctl --user daemon-reload
systemctl --user enable teams-agent.service
systemctl --user restart teams-agent.service
echo "Installed. Open it from the application menu or run: teams-agent open"
