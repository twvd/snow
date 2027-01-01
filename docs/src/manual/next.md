# NeXT computers

<div class="warning">
NeXT emulation is experimental: some of the hardware is missing (see <a href="#limitations">Limitations</a>).
</div>

Snow emulates two NeXT computers, both with a 25 MHz 68040:

* NeXTstation: four shades of grey, up to 64 MB of memory
* NeXTstation Color: 4096 colors, up to 32 MB of memory

## ROM file

Both models use the same ROM, and it is the only NeXT ROM that Snow supports: Rev 2.5, v66. The file is 128 KB
(131,072 bytes), and its SHA-256 checksum is:

```
1b753890b67095b73e104c939ddf62eca9e7d0aedde5108e3893b0ed9d8000a4
```

Choose the model and the ROM file in the ['Load ROM' dialog](starting.md#through-the-load-rom-dialog).

## Networking

We recommend the NAT link for the built-in Ethernet: choose it in 'Devices' -> 'Built-in Ethernet'. A NeXT that is set up
for a network asks the network for its address, its host name and its parent NetInfo server at startup, and waits for the
answers. Snow's NAT gateway gives all three. On another network, or with no link, the NeXT may wait at startup until you
press the key that it asks for: Control-C or 'c'.

See [Ethernet](network/ethernet.md) for the link and the gateway's settings.

## Mouse

The mouse of a NeXT is in relative mode unless you choose another mode. The absolute mode needs a
[driver](#absolute-mouse-the-tablet) in the NeXT; until it runs, the pointer doesn't move.

The NeXT mouse has two buttons, so in relative mode Snow passes the right button of your mouse to the NeXT. Where you
would right-click in Snow with a Macintosh, hold Ctrl:

| You do | What happens |
|---|---|
| Right-click | The NeXT gets the right button, while the mouse is [captured](input.md#capturing-the-mouse) |
| Ctrl+right-click | Releases the mouse. In [fullscreen and Zen mode](fullscreen.md), also opens Snow's menu |
| Ctrl+Alt+G (Ctrl+Option+G on a Mac) | Captures the mouse, or releases it |

A message reminds you of this when a NeXT starts. To turn it off, click 'Do not show again' in the message, or use
'Options -> Hide NeXT mouse toast'.

In NeXTSTEP both buttons do the same at first. To open the menu of an application with the right button, start
Preferences (double-click the clock in the dock), click the mouse icon, and choose 'Enabled' under 'Menu Button'.

### Absolute mouse: the tablet

In absolute mode the NeXT's pointer follows the host's, and Snow doesn't capture the mouse. Snow does this with a
graphics tablet that NeXTSTEP has a driver for: a SummaSketch, on serial port B. To start the driver in NeXTSTEP 3.3:

1. In the 'Load ROM' dialog, leave 'Attach a tablet to serial port B' checked, and set 'Mouse emulation' to relative.
2. Start the NeXT and log in as `root`.
3. In the File Viewer, open `NextAdmin` and double-click `InstallTablet.app`.
4. Click 'Install'. Wait for 'Connected to a SummaSketch tablet' and 'Tablet Installed' in the status area, and check
   that 'Absolute' is selected. Leave 'Pressure Pen' unchecked.
5. In Snow, choose 'Machine -> Mouse emulation -> Absolute (tablet emulation)'.

NeXTSTEP doesn't load the driver again when it restarts. After each start, go back to relative mode and repeat the steps
from step 2.

In absolute mode:

* The NeXT doesn't get the right button: the driver only knows one button of this tablet.
* Serial port B is taken. To use the port for something else, uncheck the tablet in the 'Load ROM' dialog. Absolute
  mode is then not available.

## Limitations

Snow does not emulate:

* the DSP (the Motorola 56001 signal processor)
* sound input
* the printer port
* the magneto-optical drive

The timing of the hardware is not accurate either: software may run faster or slower than on a real NeXT.
