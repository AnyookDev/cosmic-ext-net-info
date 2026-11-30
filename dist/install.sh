#!/usr/bin/env bash
# Install the Network Info applet for the current user (no root).
#
# This does not touch any other installation. The original Network Monitor
# (com.example.CosmicNetInfo, ~/.local/bin/cosmic-net-info) keeps its own
# binary, config and panel registration; this applet uses a different name,
# app id and config folder, so both can be installed at once.
set -eu

name='cosmic-ext-net-info'
appid='io.github.AnyookDev.cosmic-ext-net-info'
src="$(cd "$(dirname "$0")" && pwd)"
dest="$HOME/.local"

echo "Installing $name into $dest"

install -Dm0755 "$src/$name" "$dest/bin/$name"
install -Dm0644 "$src/$appid.desktop" "$dest/share/applications/$appid.desktop"
install -Dm0644 "$src/$appid.metainfo.xml" "$dest/share/metainfo/$appid.metainfo.xml"
install -Dm0644 "$src/$appid.svg" "$dest/share/icons/hicolor/scalable/apps/$appid.svg"

# Use an absolute Exec. cosmic-panel's PATH is the session's standard one and
# may not include ~/.local/bin, in which case the panel would list the applet
# but fail to launch it.
if grep -q '^Exec=cosmic-ext-net-info$' "$dest/share/applications/$appid.desktop"; then
    sed -i "s|^Exec=cosmic-ext-net-info$|Exec=$dest/bin/$name|" \
        "$dest/share/applications/$appid.desktop"
fi

echo
echo "Installed:"
echo "  $dest/bin/$name"
echo "  $dest/share/applications/$appid.desktop   (Exec points at the full path)"
echo "  $dest/share/metainfo/$appid.metainfo.xml"
echo "  $dest/share/icons/hicolor/scalable/apps/$appid.svg"
echo
echo "Next steps:"
echo "  1. Make sure $dest/bin is on your PATH, then log out and back in so"
echo "     COSMIC's settings daemon sees the applet."
echo "  2. Restart the panel:  pkill cosmic-panel"
echo "     (if it does not come back, the panel restarts on a backoff timer; wait)"
echo "  3. Add 'Network Info' from the panel settings applet picker."
echo
echo "Your existing installation is untouched:"
echo "  binary:      ~/.local/bin/cosmic-net-info"
echo "  config:      ~/.config/cosmic/com.example.CosmicNetInfo/v2"
echo
echo "This applet's config lives in:"
echo "  ~/.config/cosmic/$appid/v1"
echo
echo "To uninstall:"
echo "  rm -f $dest/bin/$name $dest/share/applications/$appid.desktop \\"
echo "        $dest/share/metainfo/$appid.metainfo.xml \\"
echo "        $dest/share/icons/hicolor/scalable/apps/$appid.svg"