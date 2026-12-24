# Flatpak packaging helpers

## `cosmic-config-defaults/`

A copy of the COSMIC theme default config installed on the host by
`cosmic-settings` (`/usr/share/cosmic/com.system76.CosmicTheme.{Mode,Dark,Light}`),
vendored from [`pop-os/cosmic-settings`](https://github.com/pop-os/cosmic-settings)
tag `epoch-1.12.0`, path `resources/default_schema/`.

The Flatpak manifest installs these into `/app/share/cosmic/`, which is first
in the sandbox's `XDG_DATA_DIRS`. `cosmic-config` checks user config
(`~/.config/cosmic`, bind-mounted into the sandbox via
`--filesystem=xdg-config/cosmic:rw`) before system defaults, so user-selected
theme/accent values always win.

Without these defaults, a fresh user (no
`~/.config/cosmic/com.system76.CosmicTheme.Mode/v1/is_dark`) inside the Flatpak
sandbox cannot read the host's `/usr/share/cosmic/...`, so libcosmic's
`theme::system_preference()` falls back to the compiled-in dark theme
(accent `#63D0DF` cyan) and ignores the configured accent color.

When updating, keep the file layout intact:

```text
com.system76.CosmicTheme.Mode/v1/   (2 files)
com.system76.CosmicTheme.Dark/v2/   (42 files)
com.system76.CosmicTheme.Light/v2/  (42 files)
```
