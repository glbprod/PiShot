# PiShot

Region-first screenshot tool for **wlroots** compositors (built for **labwc** on Raspberry Pi 5).

Press the key, the screen freezes and dims, drag a rectangle — done. The PNG is saved
and copied to the clipboard.

- Native capture through `wlr-screencopy` (no `grim`/`slurp`), ~0.1 s for 1080p on a Pi 5
- Frozen screen during selection: you get exactly what you saw
- Overlay through `wlr-layer-shell`, software-rendered, crosshair guides, live size label
- Single small binary (~900 KB), no `libxkbcommon` needed
- User interface and messages in French

## Usage

```
pishot [options]

  -f, --full          whole screen(s), no selection
  -o, --output FILE   write to FILE ("-" = stdout)
  -d, --delay N       wait N seconds before capturing
      --no-clip       don't copy to the clipboard
      --no-save       don't write a file (clipboard only)
      --no-notify     no desktop notification
```

| During selection          | Action                         |
|---------------------------|--------------------------------|
| drag with left button     | select region                  |
| single click / Enter      | whole screen under the pointer |
| Esc / right click         | cancel (exit code 1)           |

Files go to `$PISHOT_DIR`, or `~/Partage/Captures` by default, named
`capture_YYYY-MM-DD_HH-MM-SS.png`. Clipboard uses `wl-copy` (package `wl-clipboard`),
notifications use `notify-send` — both optional.

## Build & install

```sh
cargo build --release
install -m755 target/release/pishot ~/.local/bin/
```

## labwc keybindings

In `~/.config/labwc/rc.xml` (this replaces Raspberry Pi OS's `gui-screenshot`
when labwc runs with `-m`, which merges the system file):

```xml
<keyboard>
  <keybind key="Print">
    <action name="Execute" command="/home/USER/.local/bin/pishot" />
  </keybind>
  <keybind key="C-Print">
    <action name="Execute" command="/home/USER/.local/bin/pishot --full" />
  </keybind>
</keyboard>
```

Then `labwc --reconfigure`.

## Limitations

- Requires `wlr-screencopy-unstable-v1` and `wlr-layer-shell` (labwc, sway, Hyprland, river…).
  GNOME and KDE are not supported.
- Rotated outputs and fractional scaling are not handled yet. Integer HiDPI scales are supported.
- `--full` with several monitors assumes the same scale on every output.

## License

MIT
