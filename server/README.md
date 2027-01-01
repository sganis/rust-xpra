# xpra-server

A minimal [xpra](https://xpra.org/) server in Rust. It shows the windows of one application, with the
keyboard, the mouse and the pointer's shape, over ssh. Nothing else is planned: no audio, printing,
file transfers or other transports. Linux only.

It runs the application on an `Xvfb` of its own, and is that display's window manager. It reuses
the packet layer of the client (`../src/net`), built without the GUI.

```shell
cd server
cargo build --release      # needs nasm; TURBOJPEG_SOURCE=vendor TURBOJPEG_STATIC=1 without libjpeg-turbo 3
xpra-server start :7 [--xvfb=PATH] -- xterm
```

Without `--xvfb` it uses the `Xvfb` beside `xpra-server`, or else the one on the `PATH`. It stays in the
foreground, and exits with the application's exit status. Connect with:

```shell
xpra --remote-xpra=PATH/TO/xpra-server ssh://HOST/7
```

A new connection replaces the previous one, and the session goes on without any. `XPRA_DEBUG=1` gives
a detailed log.

What moves is sent as h264, and as the exact picture once it stops. Everything else is lossless from
the start, bar large photos.

So far it is good for a terminal or a single 3D window. Still missing: menus and dialogs, the clipboard.
