#!/bin/bash

# Create directories if needed
mkdir -p ~/.local/bin
mkdir -p ~/.local/share/applications
mkdir -p ~/.local/share/icons/hicolor/scalable/apps

# Copy files to user-local locations
install -Dm0755  target/release/cosmic-net-monitor ~/.local/bin/
install -Dm0644  data/com.example.CosmicNetMonitor.desktop ~/.local/share/applications/
install -Dm0644  data/com.example.CosmicNetMonitor.metainfo.xml ~/.local/share/metainfo
install -Dm0644  data/icons/scalable/apps/com.example.CosmicNetMonitor.svg ~/.local/share/icons/hicolor/scalable/apps/

# Ensure ~/.local/bin is in your PATH
# Add to ~/.bashrc or ~/.zshrc if not already there:
# export PATH="$HOME/.local/bin:$PATH"

# Refresh icon cache
update-icon-caches ~/.local/share/icons/hicolor/ 2>/dev/null || true

# Restart the panel so that you don't have to log out and back in
pkill -f cosmic-panel
