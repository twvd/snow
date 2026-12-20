# Floppies

Snow supports 2 or 3 floppy drives, depending on the model you are emulating.
The following drives are available, per model:

 * Macintosh 128K/512K: 2 400K drives
 * Macintosh 512Ke: 2 800K drives
 * Macintosh Plus: 2 800K drives
 * Macintosh SE (non-FDHD): 3 800K drives
 * Macintosh SE (FDHD): 3 1.44MB SuperDrives
 * Macintosh Classic: 2 1.44MB SuperDrives
 * Macintosh II (non-FDHD): 2 800K drives
 * Macintosh II (FDHD): 2 1.44MB SuperDrives

PC floppies, 720K and 1.44MB, can be used in the models with SuperDrives,
provided you have the 'PC Exchange' extension installed within the emulated
system. A SuperDrive can also format a double-density (800K or 720K) floppy as
720K; such a floppy can't be saved as MOOF, which has no 720K disk type.

## Supported image types

Snow supports sector, bitstream and flux image files. Raw flux (e.g. A2R) is
also supported, but since these images are not ment for emulator use, it is
recommended to convert them to resolved flux or bitstream (if flux accuracy
is not required) first.

Writing to flux images is (currently) not supported, these will always be
mounted as write-protected.
A MOOF image marked write-protected is mounted write-protected too.

Snow supports the following image file formats for reading:
* Apple DiskCopy 4.2 (sector-based)
* Apple Disk Archive / Retrieval Tool ('DART') (sector-based)
* Applesauce A2R 2.x and 3.x (raw flux)
* Applesauce MOOF (bitstream and flux)
* PCE Flux Image (PFI, flux)
* PCE Raw Image (PRI, bitstream)
* Raw images (sector-based)
* Any format (Mac 1.44MB or PC) supported by [Fluxfox](https://github.com/dbalsom/fluxfox)

Snow supports saving images to Applesauce MOOF, DiskCopy 4.2, raw and 2IMG
formats.

## Loading a floppy image

To load a floppy image, go to the 'Devices' menu, to the drive you want to use,
and select 'Load image' to browse to the image you want to load.

In the image browser you can view the metadata for the selected image on the right
side. To mount an image as write-protected, check the 'Mount write-protected' box.

An image can be in only one drive at a time: otherwise, what one drive writes,
the other wouldn't see. For the same reason, Snow doesn't save a floppy to the
image of a floppy in a drive. Loading the image of the floppy in a drive again
writes its changes first, with writeback on; a floppy with changes that aren't
saved stays in the drive.
For writable mounts, see [Automatic writeback](#automatic-writeback) below for
how and when changes are written to the disk image.

You can also insert an empty floppy, which you can format and write to, with
'Insert blank floppy'. Its submenu lists the sizes the drive takes: 400K for
the 400K drive of the Macintosh 128K and 512K, 400K and 800K for the 800K
drives, and 720K and 1.44MB as well for the SuperDrive. The UniDisk 3.5 of the
Apple IIe Card takes 400K and 800K. A 400K floppy has one side, as a real one:
it can't be formatted as 800K or 720K. Each blank floppy has a number,
'Blank disk 1', 'Blank disk 2' and so on, so that you can tell them apart.

## Ejecting floppies

Floppies should preferably be ejected gracefully through the emulated operating
system. To do this, drag the floppy icon on the desktop to the trash.

If your emulated system ejected your floppy and you want to re-insert it
including any changes that were made, you can click 'Re-insert last ejected floppy'
in the menu for that drive.

If the floppy had changes that weren't saved, Snow keeps it in memory, even
after you eject other floppies. 'Load recent image' lists the kept floppies
first, the last ejected one included, marked with
<span class="material-symbols-rounded">edit</span>. Each has a submenu:
 * **Insert** puts the floppy, with its changes, in the drive, with writeback as
   the 'Writeback' setting says.
 * **Write changes to the file** saves the floppy to its image, when Snow can
   write images of its format. For a blank floppy, **Write to file...** saves it
   to a new image.
 * **Save a copy as...** saves the floppy to a new image, and keeps it.
 * **Forget changes** drops the floppy and its changes (**Forget disk** for a
   blank floppy).

'Forget all writes' drops them all. Loading the image of a kept floppy asks
whether to insert the floppy with its changes, or to forget them and load the
image as it is. When Snow would ask whether to enable writeback, the same prompt
has an 'Enable writeback' checkbox. A floppy with changes can't be loaded
write-protected. Saving another floppy to the image of a kept floppy leaves the
kept floppy with no image, and its changes: you can save it to another. The kept
floppies stay when another machine starts: another ROM, a workspace or a save
state. A floppy with changes still in a drive is then ejected, and kept too. The
kept floppies aren't in save states, and are lost when Snow quits. If a save
state you load has a floppy of the same image in a drive, the kept floppy is
left with no image too.

To forcibly eject a floppy, use the 'Force eject' menu item. This is equivalent
to using a paperclip to forcibly eject a floppy on real hardware.

## Writing to floppies

The icon before the name of a drive in the menu shows its state:
 * <span class="material-symbols-rounded">save</span> indicates the floppy has
   no changes that aren't saved.
 * <span class="material-symbols-rounded">save_as</span> indicates the floppy
   has changes that aren't saved, and writeback is off.
 * <span class="material-symbols-rounded">autorenew</span> indicates
   [automatic writeback](#automatic-writeback) is enabled for the floppy.

A <span class="material-symbols-rounded">edit</span> after the name of the
floppy indicates it has changes that aren't saved to its image. With writeback
on, it shows until the changes are written back. In 'Load recent image', it marks
each image whose floppy has such changes, in a drive or kept.

'Write changes to the file' writes the changes of the floppy to its image, when
writeback is off.

'Remove disk write-protect', at the top of the drive's menu, shows for a floppy
that is write-protected: one mounted write-protected, or one whose image marks it
so, such as a locked 2IMG or a MOOF marked write-protected. It removes the
write-protect, as sliding the tab of a real floppy does, so the emulated Mac can
write to the floppy. It doesn't turn writeback on. The emulated Mac sees the
change when the floppy is inserted again: eject it, then use 'Re-insert last
ejected floppy'. Loading its image again instead reads the write-protect back from
the image. Once the Mac has written to the floppy, the next save, by writeback or
'Write changes to the file', also clears the write-protect flag of a MOOF or 2IMG
image. A floppy with flux tracks, which Snow can't write, keeps its write-protect.

To save a floppy including any changes, use 'Save as...'. The floppy then uses the
new image: its later changes, and writeback, go there, and the image it came from
stays as it was. 'Save a copy as...' saves the floppy to a new image, and the floppy
keeps its own image; it is greyed for a floppy that has no image, such as a blank
floppy. If the floppy was ejected, you can use 'Save last ejected image...' to save
the image from before the floppy was ejected, including changes. A
write-protected floppy can't be saved to its own image.

The file browser saves in the format you pick: MOOF (`.moof`), DiskCopy 4.2
(`.dc42`), raw (`.img`) or 2IMG (`.2mg`). A file name with no extension is saved
as MOOF. A copy-protected floppy, or one that
isn't formatted, can only be saved as MOOF, which keeps its tracks as they are;
the other formats only hold its sectors.

A blank floppy that you save becomes the floppy of the file you saved it to, and
takes the name of the file. Its writeback stays off: tick 'Auto-save changes
(writeback)' in the drive's menu to turn it on. Each image you save joins 'Load
recent image'.

## Automatic writeback

Snow can also write changes back to a floppy image's source file automatically,
as the emulated system writes to it. With writeback enabled for a drive, you do
not need to remember 'Save as...' - the source file is automatically saved.

Writeback is supported for MOOF, DiskCopy 4.2, raw and 2IMG images. A
DiskCopy 4.2, raw or 2IMG image holds the sectors of the disk: Snow reads them
back from the disk to write it. A disk on which a sector can't be read, such as
a copy-protected disk, can't be written back to such an image. A raw or 2IMG
image has no room for the tags of the sectors: they are lost. For other
formats, Snow can offer to convert the image to a sibling MOOF on load (see
[Behavior on floppy load](#behavior-on-floppy-load) below).

The UniDisk 3.5 of the Apple IIe Card loads and writes back the same images as
the Mac drives, and shares their recent images. It takes 400K and 800K disks, and
no copy-protected ones: it reads only the sectors of a disk.

### Enabling writeback for a drive

When writeback is on for a drive, the floppy icon in the menubar shows
<span class="material-symbols-rounded">autorenew</span>. You can toggle writeback
for the currently loaded image at any time via the 'Auto-save changes (writeback)'
checkbox in the drive's submenu under 'Devices'. The option is disabled when
the loaded image can't be written back.

### Behavior on floppy load

The file browser has a 'Writeback' checkbox beside 'Mount write-protected', for
an image Snow can write back. With it, Snow loads the image with writeback on,
without the prompts below. It still asks about a kept floppy of the image.

Otherwise, when loading a floppy, Snow may prompt you before the image is
inserted:

 * **A sibling MOOF exists.** If you load a non-MOOF image and a `.moof` file
   with the same filename exists alongside it, Snow asks whether to load the MOOF
   file instead.
 * **The image can be converted to MOOF.** If the image format does not support
   writeback but the image can be converted to MOOF (sector or bitstream
   images, but not flux-only images), Snow offers to write a sibling `.moof`
   and load that. The original file is left untouched.
 * **Enable writeback?** If the image supports writeback and isn't loaded
   write-protected, Snow asks whether to load it with writeback on.

The default behavior for each prompt is configurable under 'Options > Floppy':

 * **Writeback** (Ask each time / Always enable / Never enable) - what Snow
   does when a writeback-capable image is loaded.
 * **Convert to MOOF** (Ask each time / Always convert / Never convert) -
   whether to convert non-MOOF images to a sibling MOOF on load.

Each prompt has a 'Remember my choice' option that updates the corresponding
setting.

An image given on the command line is loaded without prompts, with writeback
only if 'Writeback' is set to 'Always enable'.

A floppy loaded write-protected has no writeback: Snow doesn't ask, and the
image file stays as it is. Nor does Snow offer writeback for an image file it
isn't allowed to write to, or one that makes its floppy write-protected, such as
a locked 2IMG or a MOOF marked write-protected: the 'Writeback' checkbox is
greyed, and Snow doesn't ask. Snow never replaces an image file it isn't allowed
to write to: a save or a writeback to it fails with an error.

### Backups

Writeback overwrites the source file. To make it easy to revert, enable
'Options > Floppy > Back up floppy image before enabling writeback'. With this
on, Snow copies the image to a timestamped sibling in the same directory just
before writeback is enabled for it, e.g. `MyDisk-bak 2026-05-14 130700.moof`.
The backup is taken once per writeback activation, not on every write.
