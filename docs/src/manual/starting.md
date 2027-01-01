# Starting a system

## Obtaining ROM files
In order to emulate a Macintosh, you need a ROM file for the model you want
to emulate. You can obtain these from an original system you own or through
other means. I cannot help you to obtain ROMs.

## Loading a ROM file

You can simply drag a ROM into the emulator window to quickly run the
emulator. This starts the emulator with the default settings and does
not work for Macintosh II (as that needs a Display Card ROM).

### Through the 'Load ROM' dialog

To load a ROM file, go to 'Machine > Load ROM' in the menu or click the
<span class="material-symbols-rounded">memory</span> icon in the toolbar.

![Load ROM dialog](../images/load_rom.png)

In the dialog that comes up, select the Macintosh model you want to emulate
and browse for the system ROM.

To emulate the Macintosh II, you also need the ROM of the Macintosh Display
Card 8-24. This ROM is usually labeled 341-0868.bin.

A Macintosh II can have a video card in each of its NuBus slots. More than
one display is experimental: the dialog shows a warning. Snow then shows
every display, arranged as the Monitors control panel of the emulated Mac
arranges them. A NuBus slot can also hold an Apple Ethernet NB Twisted-Pair
Card, which needs no ROM file (see [Ethernet](network/ethernet.md)).

The boot ROM of an Apple Lisa is two chips, which Snow needs merged into one
file (see [Apple Lisa boot ROM](#apple-lisa-boot-rom)).

Snow will validate whether your ROM file is correct for the selected model
and the integrity of the file.

<span class="material-symbols-rounded">check_circle</span> indicates the
correct file was selected.

<span class="material-symbols-rounded">error</span> indicates the selected
file is not correct. An error message will tell you what's wrong.

Once everything is good, you can click 'Load and run' to proceed. Snow will
remember the location of the ROM for each model so it is easy to launch
the same model next time.

### Apple Lisa boot ROM

The boot ROM of a Lisa is two chips of 8 KB, and its dumps usually come as one
file per chip. Snow needs the two merged into a single file of 16 KB. It says
'Unknown or unsupported ROM file' if you select the file of one chip.

| Boot ROM | High chip  | Low chip   | Models                           |
|----------|------------|------------|----------------------------------|
| Rev F    | 341-0175-F | 341-0176-F | Lisa 1, 2/5, 2/10                |
| Rev H    | 341-0175-H | 341-0176-H | Lisa 1, 2/5, 2/10                |
| Rev 3A   | 341-0347-A | 341-0346-A | Lisa 2/5, 2/10 with a Screen Kit |

To merge them, you need Python 3 and the script
[lisa-rom-merge.py](https://github.com/twvd/snow/blob/master/core/src/lisa/lisa-rom-merge.py).
Give it the file of the high chip, the file of the low chip, and the name of
the new file:

```
python3 lisa-rom-merge.py 341-0175-h.bin 341-0176-h.bin lisa-rev-h.rom
```

Then select the new file in the 'Load ROM' dialog. A Lisa needs no other ROM
file, unless you add a Parallel Interface Card, which has its own ROM
(341-0193).

### Advanced settings

In the 'Load ROM' dialog additional advanced settings can be configured:

 * Persist PRAM: loads and saves the RTCs PRAM into a file rather than
   starting blank and keeping it in memory.
 * Extension ROM: allows for loading an additional ROM into the extension
   ROM memory region of the emulated Mac.
 * Mouse emulation: see [mouse emulation](input.md#mouse).
 * Use 800K floppy drive on Macintosh 128K/512K: attaches an 800K,
   double-sided floppy drive to these models. This is non-standard but allows
   for emulating some interesting scenarios where these combinations do work.
 * Disable ROM validation: does not check whether the provided ROM file(s)
   are valid for the selected model. This allows for loading modified ROMs.
 * Start in fast-forward mode: see [debugging](debugging/).
