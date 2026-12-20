# PiShot

Region-first screenshot tool for **wlroots** compositors (built for **labwc** on Raspberry Pi 5).

Press the key, the screen freezes and dims, drag a rectangle, adjust it if needed and
press Enter — done. The PNG is saved and copied to the clipboard.

- Native capture through `wlr-screencopy` (no `grim`/`slurp`), ~0.1 s for 1080p on a Pi 5
- Frozen screen during selection: you get exactly what you saw
- Overlay through `wlr-layer-shell`, software-rendered, crosshair guides, live size label
- Pixelate tool to hide sensitive areas before saving
- Clipboard: file path *and* image at once
- Single small binary (~900 KB), no `libxkbcommon` needed
- User interface and messages in French

## Usage

```
pishot [options]

  -f, --full          whole screen(s), no selection
  -q, --quick         capture as soon as the button is released (no adjusting)
  -o, --output FILE   write to FILE ("-" = stdout)
  -d, --delay N       wait N seconds before capturing
      --no-clip       don't copy to the clipboard
      --no-save       don't write a file (clipboard only)
      --no-notify     no desktop notification
```

| During selection                    | Action                                         |
|-------------------------------------|------------------------------------------------|
| drag with left button               | draw a region (drag outside it to start over)  |
| hold Space while dragging           | move the region instead of resizing it         |
| drag an edge / corner handle        | resize the region                              |
| drag inside the region              | move the region                                |
| arrow keys (Shift: 10 px)           | move the region by 1 px                        |
| Ctrl + arrow keys (Shift: 10 px)    | resize from the bottom-right corner            |
| Enter / double click inside         | capture the region                             |
| single click / Enter, no region     | whole screen under the pointer                 |
| Esc / right click                   | drop the region; with no region, cancel (exit code 1) |

### Pixelate (hide sensitive areas)

Once a region is selected, a small toolbar appears below it:
**adjust** · **pixelate** │ **undo** · **capture**.

In pixelate mode, drag inside the selection to hide an area (addresses, passwords,
faces). The preview is exactly what gets saved: blocks are averaged on a fixed grid,
so the original pixels are **not** recoverable from the PNG.

| Key                         | Action                                  |
|-----------------------------|-----------------------------------------|
| `P`                         | toggle pixelate / adjust                |
| Backspace, Ctrl+Z           | remove the last pixelated area          |
| Esc / right click           | back to adjust mode                     |
| Enter, ✓ button             | capture                                 |

Files go to `$PISHOT_DIR`, or `~/Partage/Captures` by default, named
`capture_YYYY-MM-DD_HH-MM-SS.png`.

The clipboard holds both the file path and the image (through `wlr-data-control`, served
by a small background `pishot --serve-clip` process that exits as soon as something else
is copied). Each app pastes what it understands: a terminal or text field gets the path,
an image editor or chat gets the picture, a file manager gets the file (`text/uri-list`).
Without `wlr-data-control`, PiShot falls back to `wl-copy` with the path only.
Notifications use `notify-send` (optional). Errors and crashes are also reported
with a notification (unless `--no-notify`), since a keybinding has no terminal to show them.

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
  <keybind key="S-Print">
    <action name="Execute" command="/home/USER/.local/bin/pishot --quick" />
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
- Fractional scaling is not handled yet. Integer HiDPI scales and rotated or flipped outputs are supported.
- `--full` with several monitors assumes the same scale on every output.

## License

MIT
