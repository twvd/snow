# Keyboard/mouse

## Keyboard

For non-ADB Macintosh models (128K, 512K, 512Ke and Plus), Snow emulates the
Apple M0110 keyboard with the following layout:

```  
,---------------------------------------------------------.
|  `|  1|  2|  3|  4|  5|  6|  7|  8|  9|  0|  -|  =|Backs|
|---------------------------------------------------------|
|Tab  |  Q|  W|  E|  R|  T|  Y|  U|  I|  O|  P|  [|  ]|  \|
|---------------------------------------------------------|
|CapsLo|  A|  S|  D|  F|  G|  H|  J|  K|  L|  ;|  '|Return|
|---------------------------------------------------------|
|Shift   |  Z|  X|  C|  V|  B|  N|  M|  ,|  .|  /|        |
`---------------------------------------------------------'
     |Opt|Mac |         Space               |Enter|Opt|    
     `------------------------------------------------'    
```

For Macintosh models with ADB, Snow emulates the Apple extended keyboard
M0115 with the following "U.S. Domestic" layout:

```
,---.   .---------------. ,---------------. ,---------------. ,-----------.             ,---.
|Esc|   |F1 |F2 |F3 |F4 | |F5 |F6 |F7 |F8 | |F9 |F10|F11|F12| |PrS|ScL|Pau|             |Pwr|
`---'   `---------------' `---------------' `---------------' `-----------'             `---'
,-----------------------------------------------------------. ,-----------. ,---------------.
|  `|  1|  2|  3|  4|  5|  6|  7|  8|  9|  0|  -|  =|Backspa| |Ins|Hom|PgU| |NmL|  =|  /|  *|
|-----------------------------------------------------------| |-----------| |---------------|
|Tab  |  Q|  W|  E|  R|  T|  Y|  U|  I|  O|  P|  [|  ]|  \  | |Del|End|PgD| |  7|  8|  9|  -|
|-----------------------------------------------------------| `-----------' |---------------|
|CapsLo|  A|  S|  D|  F|  G|  H|  J|  K|  L|  ;|  '|  Return|               |  4|  5|  6|  +|
|-----------------------------------------------------------|     ,---.     |---------------|
|Shift   |  Z|  X|  C|  V|  B|  N|  M|  ,|  ,|  /|Shift     |     |Up |     |  1|  2|  3|   |
|-----------------------------------------------------------| ,-----------. |-----------|Ent|
|Ctrl |Opt | Cmd |        Space            | Cmd |Opt |Ctrl | |Lef|Dow|Rig| |      0|  .|   |
`-----------------------------------------------------------' `-----------' `---------------'
```

These are currently the only keyboard layouts supported. If you experience
issues with incorrect key presses inside the emulated system, particularly with
localized operating systems, change the keyboard layout to "U.S." or "U.S. Domestic"
(Apple menu > Control Panel > Keyboard).

![Keyboard control panel](../images/keyboard_settings.png)

### Command key

To use the Command key on a MacOS host, you can simply use the Command
button on the host system.

On Windows and Linux hosts, you can use the right ALT key. The 'Super' key
(the Windows key) is also mapped to the Command key, but this key is often
not forwarded by the operating system. On Windows, you can use SHIFT+WIN to
press the Command key, but since this is rather inconvenient, Snow provides
the right ALT or CTRL as an alternative.

To enable or disable mapping an alternate key for Command, use the menu item
'Options > Input > Map alternate Cmd key'. This option persists globally.

### Power key

The Power key of the Apple Desktop Bus keyboards (the triangle key) is on the
Menu key of PC keyboards. On the Macintosh LC with the Apple IIe Card,
Control-Power is the Apple IIe's Control-Reset.

The 'Machine > Power key' menu item and the ◁ toolbar button press the
Power key too. The toolbar button holds the key down until the mouse
button is released. Under System 7, the key brings up the dialog that
asks whether to shut down.

On a NeXT, the menu item and the toolbar button press the power key of its
keyboard for a moment. NeXTSTEP then offers to turn the computer off.

## Mouse

Snow supports two ways of emulating the mouse, which can be chosen under
'Advanced' in the [Load ROM dialog](starting.md) or in the 'Machine ->
Mouse emulation' menu while the emulator is running.

### Absolute positioning (default)

Absolute mouse positioning to provide an intuitive way of using
the mouse. Moving the mouse cursor over the display of the emulated
system will move the mouse on the emulated system. When entering the edge of
display, the cursor will immediately jump to that location. The speed of
the mouse matches that of the host system.

To achieve this, Snow patches a couple of global variables in the memory of the
Mac. This makes this mode unsuited for certain games and non-original operating
systems and ROMs.

A NeXT has no such variables. Its absolute mode emulates a graphics tablet, which
needs a driver in the emulated system: see
[Absolute mouse: the tablet](next.md#absolute-mouse-the-tablet).

### Relative positioning / hardware mouse emulation

This mode emulates the Macintosh mouse on the lowest level, but since hardware
mice only signal relative movement to the computer, it only passes relative
movements to the emulated system. This may make it harder to control the mouse,
but it provides the most accurate emulation experience and works best with
some games (e.g. first person shooters) and non-original software.

Relative positioning mode works best when using Snow [fullscreen](fullscreen.md)
or by using mouse capture (see below).
When switching to fullscreen mode, Snow will automatically switch to relative
positioning mode and back to the original mode when leaving fullscreen. This
behavior can be enabled/disabled using the 'Options > Input > Use relative mouse
in fullscreen' menu option. This option persists globally.

#### Capturing the mouse

Because a hardware mouse only reports movement, the host cursor and the cursor
of the emulated system drift apart and the host cursor can wander off the
emulated display or even out of the window entirely. To prevent this, Snow
captures the mouse: the host cursor is confined to the Snow window and hidden
for as long as the emulated system has the mouse.

Click the emulated display to capture the mouse and **right-click to release it
again**. When mouse capture is enabled, mouse movements will only register
when the mouse is captured (after the display is clicked).

**Ctrl+Alt+G** (Ctrl+Option+G on a Mac) also captures the mouse and releases it.
Use the left Ctrl and Alt keys. The emulated system does not get the G. In
absolute positioning mode, or with mouse capture disabled, the shortcut does
nothing and the emulated system gets all three keys.

On a [NeXT](next.md#mouse), the emulated system gets the right mouse button:
use Ctrl+right-click to release the mouse.

Mouse capturing can be enabled/disabled using the 'Options > Input > Capture
mouse (relative mode)' menu option and is enabled by default. This option
persists globally.

Note that absolute positioning mode never captures the mouse.

#### Mouse speed

The 'Options > Input > Relative mouse speed' slider scales the movement passed to
the emulated system, from 0.25x to 4x. This setting only affects
relative positioning mode and persists globally.
