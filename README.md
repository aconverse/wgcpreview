# wgcpreview

A small Windows Graphics Capture (WGC) preview tool. It opens a window that mirrors either the primary monitor or a specific target window, scaled to fit in half the primary monitor, with its aspect ratio preserved.

## Build & run

```
cargo run --release
```

By default the capture source is the primary monitor.

## Targeting a specific window

Pass `--hwnd <hex>` (or `--hwnd=<hex>`) to capture a specific top-level window instead of the monitor. The value is a window handle in hexadecimal; the `0x` prefix is optional.

```
cargo run --release -- --hwnd 0x000A1B2C
cargo run --release -- --hwnd=A1B2C
```

Use a tool like Spy++ or `GetForegroundWindow` to find the HWND of the window you want to capture.

## Hotkeys

The preview window registers the following accelerators:

| Shortcut | Action |
| --- | --- |
| Ctrl+B | Toggle magenta borders around reported dirty rects |
| Ctrl+H | Toggle "hide from capture" (`WDA_EXCLUDEFROMCAPTURE`) on the preview window itself, so it doesn't feed back into monitor captures |
| Ctrl+A | Toggle always-on-top |
