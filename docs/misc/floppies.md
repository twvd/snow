# Floppy disks

This document describes how a floppy disk gets from an image file on the host into an emulated
drive, and how the guest's writes get back to the file. The drives are devices of the
[device model](device-model.md) whose function is Floppy
([Functions and their status](device-model.md#functions-and-their-status)). What the frontend's
menu does with them is in [frontend.md](frontend.md).

## Words

- **Image** (image file): a file on the host that holds a floppy disk, such as a MOOF, WOZ,
  DiskCopy 4.2 (.dc42), raw (.dsk, .img) or 2IMG (.2mg) file. "Image" always means the file.
- **Load / save**: read an image file from the host, write one to the host. These words mean
  nothing else.
- **Floppy data**: the content of a floppy disk in memory, which the drive reads and the guest
  changes. It is made from an image; the guest's writes change the data, not the file. It comes
  in two forms: the bits of its tracks (`FloppyBitData`), or the data of its sectors
  (`FloppySectorData`). A 5.25" disk has a form of its own (`Floppy525BitData`).
- **Parse**: turn the bytes of an image into floppy data. A parser reads one image format.
- **Track, bit cell, sector**: a disk turns under the drive's head, and each turn of a track is
  a stream of bit cells, as the controller reads them. On a formatted track, the cells encode
  sectors: the blocks of data the guest's operating system reads and writes, 512 bytes on a Mac
  disk. GCR and MFM are the two ways the cells encode the sectors: GCR on 400K and 800K Mac
  disks, MFM on 720K and 1.44MB PC disks, which a SuperDrive also reads.
- **Encode**: turn sectors into the bit cells of tracks, as a drive would format and write them.
- **Decode**: read the sectors back from the bit cells of tracks, as a drive reads them.
- **Writeback**: the guest's writes go back to the image the disk came from, while the guest uses
  the disk. It is off unless the user turns it on.

## Disks and the floppy manager

Core (`core/src/devices/floppy_manager.rs`) holds a disk as a **`FloppyDisk<D>`**: its floppy
data `D`, in the form the drive works on, and what goes with it:

- `id`: the number of the disk, by which the frontend names it. It is made with the disk, isn't
  used twice while Snow runs, and stays with the disk in a drive or out of it;
- `image`: the `ImageFile` the disk came from, or none for a disk that has no file;
- `title`: the name of the disk, for the user;
- `write_protected`: the drive records nothing on the disk;
- `dirty`: the disk has writes that aren't saved to a file;
- `writeback`: the writes go to the image file;
- `written` and `last_write`: when the drive last wrote, for the rule below.

A disk has one owner at a time. While it is in a drive, the drive owns it, in the form it works
on, which its `FloppyInfo` names (`form`): a Mac drive holds a `FloppyDisk<FloppyBitData>`, the
UniDisk 3.5 a `FloppyDisk<FloppySectorData>`, a 5.25" drive a `FloppyDisk<Floppy525BitData>`.
When a disk moves, it is an
**`AnyFloppyDisk`**, an enum with one case for each form, boxed: a drive checks the form when it
takes the disk, and never again. A drive lends its disk to the manager as a **`FloppyDiskMut`**,
the same cases with a borrow.

The **`FloppyManager`** does the file work for the drives. The emulator holds one, and calls it
for the requests of the frontend that concern a floppy drive. It:

- **loads** an image file and puts the disk in the drive (`FloppyFunction::insert()`). For a
  3.5" drive, it loads any image with `files::load()`. It then encodes sectors into tracks for a
  drive of bits, or decodes tracks into sectors for a drive of sectors, which refuses a disk
  with a sector that can't be read. A drive of sectors whose `FloppyInfo` lists `short_images`
  also takes a raw image shorter than a disk, as some boot floppy images are
  (`files::load_short_image()`): the start of the smallest disk of those types that holds it,
  the rest blank. Such a file is written back as long as it was, or longer to hold the last
  sector past its end that isn't blank; saved from a drive of bits, it becomes a whole disk.
  Other drives refuse a short file: it is more likely a disk of
  another machine, such as a 140K Apple II disk. For a 5.25" drive, it loads a 5.25" image with
  `files::load_525()`. A `FloppyAccessMode` says how the disk goes in: write-protected,
  without writeback, or with writeback. A refused load leaves the drive as it was;
- **refuses an image file in two drives**. Each drive would load its own copy of the file: the
  writes to one copy would be lost when the other is written back, and the other drive wouldn't
  see them. Two disks are of one file when their image files have the same path, links
  followed. The emulator lists the image files of the disks in the other drives for each load
  and re-insert, and those of all the drives for each save;
- **keeps one disk for each image file**. A save to the file of a disk in a drive is refused:
  that disk would hold what the file no longer does, and its writes would overwrite the save. A
  disk the manager holds of the file the save goes to is dropped, or, if it has writes, loses
  its file and stays kept with them. A copy isn't saved to the disk's own file. A load drops a
  disk the manager holds of the file with no writes: re-inserted, it would bring back an older
  copy over the writes of the disk read from the file. Loading the file of the disk in the
  drive writes that disk back first, if its writeback is on; the disk read from the file then
  replaces it, and isn't kept. A disk that still has writes stays, and the load is refused;
- **writes back** a disk, after each batch of instructions, and while the machine is paused, when
  its writeback is on, it has writes, and one of these comes first: its drive's motor stops
  (`FloppyFunction::take_activity()`), or a second passes after its last write, or after its
  writeback is turned on (`FloppyDisk::writeback_due()`). A drive notes each write in the disk's
  `written` flag, and reads no clock; the manager notes the time. A disk is written back at once
  when it leaves its drive, by a menu eject or another, and at quit. After a failed save, the next
  try is at the next write or stop;
- **takes the ejected disks** of the drives (`FloppyFunction::take_ejected()`), and writes them
  back if their writeback is on. It keeps the last disk ejected from each drive, moved and not
  copied, with its image file and its writeback setting, and tells the frontend with the
  `FloppyEjected` event. "Re-insert last ejected floppy" puts that disk back in its drive, and
  "Save last ejected image..." saves it. The status of a drive (`FloppyStatus`) gives
  the number of that disk, if the manager holds it;
- **keeps the writes** of a disk that leaves its drive unsaved: with writeback off, or after a
  failed writeback. A disk with writes that a later eject pushes out of its drive's last
  ejected slot goes to the kept list. Loading the file of a disk with writes, kept or the last
  ejected disk of a drive, inserts that disk instead of reading the file, without writeback:
  the file isn't changed. The disk goes in writable only: a write-protected disk is never
  written back, so its writes would be stuck.
  The disks with writes, kept or the last ejected disk of a drive, are listed with their
  numbers (`KeptFloppy`), by which the frontend asks to insert one, write it to its file, save
  it to a new file, or forget it. The emulator sends the list (`KeptFloppies` event) when it
  changes;
- **writes the disk of a drive to its file** on request (`FloppyManager::write()`), whatever
  its writeback setting, for "Write changes to the file";
- **converts a disk** to the form of the drive it goes in (`AnyFloppyDisk::convert_for_drive()`):
  bits are decoded into sectors, sectors encoded into bits. Its image file, title,
  write-protect, writes and writeback setting go with it. A disk on which a sector can't be read
  stays bits, and a disk of a size the drive doesn't take is refused, as is a Twiggy disk in a
  Mac drive. A blank disk stays blank;
- **makes disks that have no file**: a blank disk of a type the drive's `FloppyInfo` lists,
  unformatted, titled "Blank disk" and its number, from 1, so that two blank disks are told
  apart; and the disk of an image built into the frontend, such as the BlueSCSI Toolbox disk;
- **saves a disk to a new file** (`FloppyDiskMut::save_as()`), for "Save as...": the extension
  of the file picks its format, MOOF with none (`files::create()`, `files::SAVE_FORMATS`). The
  new file becomes the disk's file: its later writes, and its writebacks, go there, and the file
  it had stays as it was. Saved to its own file, the disk is written back to it, which keeps the
  rest of the file, such as a DiskCopy 4.2 name. A write-protected disk is refused there. A disk
  with no file, such as a blank disk, takes the name of the file as its title, which the file
  holds too, so the file shows that name when it is loaded again;
- **saves a copy of a disk** (`FloppyDiskMut::save_copy()`), for "Save a copy as...": the
  disk keeps its file and its writes. The last ejected disk of a drive, and a kept disk, are
  saved as a copy when they have a file, and become the disk of the new file when they have
  none.

The disks the manager holds outlive the machine. When an emulator quits, the frontend takes its
manager (`Emulator::take_floppies()`), and gives it to the next emulator (`set_floppies()`): for
another ROM or a workspace. `take_floppies()` first ejects the disks in the drives that have
unsaved writes, so the manager holds them too. They are lost when a save state is loaded, which
replaces everything, and when Snow quits.

## The floppy crate

The `floppy` crate holds what isn't tied to a drive:

- **`FloppyBitData`**: floppy data as the bits of its tracks. Each track holds bit cells, or the
  flux transitions of a track read from a flux image. It also holds the disk's type
  (`FloppyType`: 400K, 800K, 720K, 1.44MB, 2.88MB, or the Lisa 1's Twiggy), its title and
  its metadata.
  `decode()` turns it into a `FloppySectorData`, for the type the disk is formatted as
  (`formatted_type()`, from track 0). A double-density disk is formatted as GCR on one side
  (400K) or both (800K), as the format byte of its sectors says, or as 720K MFM, whatever type
  it came as: a SuperDrive formats it in either mode, and the guest can reformat a disk of one
  type into another. Every disk has two sides, and only a 400K drive lacks the upper head. Side 1
  of a 400K disk is empty until a two-sided drive writes there: the drive reads it as noise
  (`FloppyStream::read_cell()`). An 800K disk formatted again on one side keeps its old sectors
  on side 1, as a real one does: the format byte says not to read them. `decode()` checks each
  sector as a drive does, and fails if one can't be read, as on a track of copy protection. A
  disk with no sector at all is a blank one.
  The decoders are in `macformat.rs` (GCR) and `mfmformat.rs` (MFM). There is no decoder for a
  Twiggy disk, so Snow doesn't save one as MOOF.
- **`FloppySectorData`** (`sectors.rs`): floppy data as the data of its sectors, in logical
  order, with the tags of a GCR disk, its type and its title. It holds no bit cells, so what
  only the tracks hold, such as copy protection, isn't there. It knows which tracks are
  formatted: on a blank disk (`new_blank()`), none is, until the guest formats it. A drive must
  report an error for a sector of an unformatted track (`is_sector_formatted()`), as a real one
  finds no sector there. Images of the sector formats are always formatted, and a disk with an
  unformatted track can't be saved in them (`check_formatted()`). `encode()` turns it into a
  `FloppyBitData`: GCR for 400K, 800K and Twiggy disks, MFM (through the optional fluxfox
  library) for 720K, 1.44MB and 2.88MB disks. A 720K or 2.88MB disk can't be saved as MOOF, whose
  reference has no disk type for them, and a 2.88MB disk can't be saved as DiskCopy 4.2, which has
  no encoding for it. A Mac drive refuses a 2.88MB disk: not even a SuperDrive reads one. A
  Twiggy disk has 46 tracks a side, in zones of 22 down to 15 sectors (`twiggy.rs`), side 0 first.
- **Parsers**, in `loaders/`: one type per image format, each a `FloppyImageLoader` that turns
  the bytes of an image into a `FloppyBitData`. The raw, DiskCopy 4.2 and 2IMG parsers first
  parse the image into a `FloppySectorData` (`RawImage::parse()`, `Diskcopy42::parse()`,
  `TwoImgData::to_sectors()`), then encode it. DART images are encoded as they are parsed.
  `Autodetect` finds the format of an image from its bytes and calls its parser.
- **Writers**: a `FloppyImageSaver` writes a `FloppyBitData` into an image; only MOOF has one.
  The sector formats are written from a `FloppySectorData`: `RawImage::write()` writes the data
  alone, `TwoImg::write()` keeps the header and the comment of the file the sectors came from,
  and `Diskcopy42::write()` keeps the disk name of the file and the bytes after its tags, and
  sets its type bytes from the disk's type (`Dc42Header`). A DiskCopy 4.2 name is in the Mac's
  character set, MacRoman: the title is read from it, and a new file takes the title in
  MacRoman, with "?" for a character MacRoman lacks. A raw or 2IMG image has no tags: they are
  lost.
- **Image files** (`files.rs`): `files::load()` reads an image file and gives two things: the
  floppy data, as a `FloppyData` (`Bits` or `Sectors`, the form the image stores), and an
  `ImageFile`, the object that stands for the file from then on. `ImageFile` is a trait with one
  type for each format: `MoofFile`, `Dc42File`, `RawFile`, `TwoImgFile`, and `ReadOnlyFile` for
  the formats Snow only reads. The object knows the file's path and format, says whether Snow
  can save to it (`can_save()`), and saves floppy data to it (`save()`). A save writes a
  temporary file next to the image, then renames it over the image, so a crash in the middle
  leaves the old image whole. An image reached through a symbolic link is saved in the file the
  link points to, and the link stays; the image keeps its permissions. A `MoofFile` saves bits,
  encoding sectors, and only when no track holds flux transitions. A `Dc42File`, `RawFile` or
  `TwoImgFile` saves sectors, decoding bits; it keeps what it read of its file's header to write
  it again.

| Format | Parsed from | Saved |
| --- | --- | --- |
| MOOF | Bit cells, or flux | Yes |
| WOZ, A2R, PFI, PRI, Bitfile, fluxfox formats | Bit cells, or flux | No |
| DiskCopy 4.2, raw, 2IMG (ProDOS order) | A `FloppySectorData` | Yes, from sectors |
| DART | Sectors, encoded into tracks | No |

## The drives

### The Mac's drives

The 400K, 800K and SuperDrive drives sit on the connectors of the IWM or SWIM, the Mac's floppy
controller. The controller reads and writes the bit cells of the disk, one at a time, as the
disk turns. A call through a trait for each bit would be too slow, so the drive hands the
controller a struct, `FloppyStream` (`core/src/mac/swim/stream.rs`), which holds the drive's
disk. The disk is a `FloppyDisk<FloppyBitData>`, in line in the stream: reading a bit follows no
pointer. An empty drive holds no disk.

A Mac drive knows nothing of files:

- **Insert**: the drive takes a disk of bits. A disk already in the drive is ejected first.
- **Write-protect**: a disk is write-protected when the user mounts it so, or when it has
  flux tracks, which can't be written. This is worked out once, when the disk is made. The
  write-protect flag of an image file (MOOF, WOZ, 2IMG) is ignored: it is often set on images
  of original disks, and a game that writes to its disk then fails. The drive records nothing
  the guest writes to a write-protected disk. Each write it records sets the disk's `dirty`.
- **Writeback**: only when the disk's `ImageFile` can save and the disk isn't write-protected,
  and only when the user turns it on.
  The drive tells the manager when its motor stops.
- **Eject**: the drive keeps the ejected disk until the manager takes it.
- **Reformat**: each track of a disk has a fixed length, which fits one mode, GCR or MFM. The
  SuperDrive formats a double-density disk in either mode: in MFM mode it spins such a disk at
  600 rpm, twice as fast as a 1.44MB disk, so that a cell is 1 us in both. When it writes a
  whole turn over a track of the other mode, the track takes the length of a turn in the new
  mode. A track of 90,000 cells or more is MFM. Only the SuperDrive does this, and only on a
  disk that isn't write-protected.

### The drives of the Apple IIe Card

The Apple IIe Card for the LC adds two kinds of drive, on its own bus (`Floppy:PDS_LC.0`):

- **The UniDisk 3.5** reads and writes 512-byte blocks, not bit cells. It takes a 400K or 800K
  disk of sectors from the manager, from the same images as a Mac drive. It reads the tags of a
  sector as zeros, and drops the tags the guest writes. A block of an unformatted track is error
  `$27`. The FORMAT command formats both sides, so any disk becomes an 800K one. Each write sets
  the disk's `dirty` and `written`. It has no motor to stop: a writeback is due a second after the
  last write, or when the disk leaves the drive. The guest ejects the disk with the CONTROL
  command; the manager then keeps it as any ejected disk.
- **The 5.25" Disk II drive** reads the bit cells of a 5.25" disk. Its head stops on
  quarter-tracks, and each disk has its own bit rate, so its floppy data is its own type,
  `Floppy525BitData` (`floppy/src/bits525.rs`), never converted to or from the other forms. It
  takes a disk from a .dsk, .do, .po, 2IMG or WOZ image. It never writes: its disks are
  write-protected.

The 5.25" disk isn't in save states: the user inserts it again after loading a state.

### The Lisa's drives

The Lisa's floppy controller is a 6504 with its own ROM, which reads and writes whole sectors
for the 68000 through a shared RAM. Snow simulates the controller at that level
(`core/src/lisa/fdc_sim.rs`), so its drives work on sectors: a drive holds a
`FloppyDisk<FloppySectorData>`, from the same images as a Mac drive.

- The Lisa 2's drive takes 400K disks, of 800 sectors. The 800K drive, an option of the
  2/10, takes 400K and 800K disks, and gives the controller the sides of the disk. A format
  there sets the size of the disk, as on a Mac: two sides make it an 800K one. The Lisa 1's two
  Twiggy drives take Twiggy disks only.
- Each sector has 12 bytes of tags, which the Lisa's file system uses. A raw image has none:
  the drive gives such a disk tags of zeroes.
- On an unformatted track, a read is error `$17`, a write `$18` and a verify `$15`: the guest then
  offers to format the disk. The controller formats a track or the whole disk, with zeros.
- Each write sets the disk's `dirty` and `written`. A writeback is due a second after the last
  write, or when the disk leaves the drive.
- The guest ejects the disk; the manager then keeps it as any ejected disk. A Twiggy drive
  has an eject button: the menu's eject presses it, and the guest then ejects the disk.

### The NeXT's drive

The NeXT's floppy controller, an Intel 82077, reads and writes whole sectors, so its drive
(`core/src/next/floppy.rs`) holds a `FloppyDisk<FloppySectorData>`: a 720K, 1.44MB or 2.88MB
disk, from the same images as a Mac drive. Its `FloppyInfo` lists the three types in
`short_images`: NeXT's own boot floppy images can be shorter than a disk. On an unformatted track,
the controller finds no address mark: the guest formats the disk track by track. Each write sets the
disk's `dirty` and `written`; a writeback is due a second after the last write, or when the disk
leaves the drive. The guest ejects the disk.

## Known limits

What the floppy emulation leaves out for now, because no document describes it, no known
software depends on it, or it is work of its own.

### Reads at the edge of a window

The IWM counts clocks (CLK) between two transitions and puts the interval in a bit cell window
(IWM specification, rev 19, p. 4). On a real drive, noise and changes in the motor's speed
sometimes push an interval close to the edge of a window into the next window. On a Macintosh
SE, an interval 2 CLK inside the start of the "001" window read as "01" 0.8% of the time, and
one at the last count of "001" read as "0001" 0.2% of the time. Snow has no noise. Flux tracks
go through the windows with their recorded intervals. Bitstream tracks, made of bits of one
length, go into the shift register one bit a cell, without windows.

### Where the noise of a run of zeros starts

After several cells with no transition, a drive picks up noise on RD, and gives transitions at
random times. Snow reads up to 4 cells with no transition as they are, and gives a random bit
for each cell from the 5th on. A Macintosh SE reading a real floppy read a run of 4 zeros clean
44% of the time, and a run of 5 zeros 10% of the time.

### Reading again after L6

Nothing is read while L6 is high (IWM specification, rev 19, p. 3). On a Macintosh SE, the IWM
also seems to miss transitions for about 10 CLK after L6 goes low again. On dense tracks read
right after a status read, 8 to 21% of reads show a 0 where two 1s were written. No document
gives this time, and Snow starts reading again at once.

### Tracks written by the guest

A track the guest writes is stored as bits, one per cell the IWM wrote. The cell length of the
write is not kept: a track written with the 7 MHz clock descriptor and read with the 8 MHz one
reads as written, where a real drive returns intervals that can fall near a window edge.

### Other drive registers on RD

The drive puts the register the controller selects on RD (800K drive ERS 669-0452-A, 3.2.4).
The IWM reads bits only with the read data there, RDDATA0 or RDDATA1. Snow takes any other
register as a steady level: the 60 pulses a turn of /TACH, which a real IWM would read as
transitions, are left out.

### Noise on RD from flux tracks

After a run of cells with no transition, a drive puts out noise on RD, which the IWM reads as
bits. On a bitstream track, RD read as a status bit shows that noise too. On a flux track, the
noise is made only when the next transition comes, and RD read as a status bit doesn't show it.

### Flux tracks in the SWIM's MFM mode

The SWIM reads flux tracks only in IWM mode. In its MFM mode (the ISM), a flux track reads as
nothing, and the head stays where the IWM left it on the track.

### When the SWIM sees an access

On the Macs other than the compact ones, the SWIM sees an access at the start of its bus
cycle, before the wait states. The real I/O controllers strobe it later in the cycle, at a time
no document gives.

### Undriven reads on the Macs other than the compact ones

A read that the IWM or SWIM doesn't answer, with A0 high in IWM mode or A3 low in its MFM mode,
leaves the data bus undriven. On a Macintosh SE, such a read gives the last value on the byte
lane: the low byte of the word the CPU fetched last. Snow does the same on the compact Macs. On
the other Macs, nobody has measured it: Snow returns the machine's open-bus value, $FF on the
LC and LC III, 0 on the others.

### The Apple IIe Card's 5.25" drives

Their disks can be read but not written: the IWM's synchronous mode has no write path, and
5.25" tracks are not decoded back into sectors. What a status read does in synchronous mode is
not modelled either.

## The frontend

The frontend asks the emulator to load an image into a drive, insert a blank disk, eject a disk,
save it, or turn its writeback on or off. It never holds a disk. Before it loads an image that
isn't write-protected into a drive that writes, it decides on writeback for an image of a format
Snow writes back (MOOF, DiskCopy 4.2, raw, 2IMG), as the user chose in Floppy > Writeback (ask,
always, never), and asks for it with the load (`LoadFloppy`). A saved image joins the recent
images. The status of a drive gives the image file of its disk (`FloppyStatus::image`), which
"Save a copy as..." needs. "Load recent image" lists the kept disks first, in the menu of a
drive that writes, each with a submenu to insert it, write its changes to its file (or to a new
file, for a disk with no file), save a copy, or forget it; "Forget all writes" ends the list. A
pencil marks a disk with writes that aren't saved: after the title of the disk of a drive, and
after each recent image whose disk has some, in a drive or kept. The icon before a drive with
such a disk is the floppy with a pencil (save_as), unless writeback is on. The file dialog has a
"Writeback" checkbox beside "Mount write-protected": with it, the image is loaded with
writeback, which isn't asked. Loading an image of which a disk is kept asks whether to insert
that disk, or forget it and load the image as it is, and for writeback if it is to be asked. A
kept disk goes in with writeback as any load decides it (`InsertKeptFloppy`). For an image it
can't write back, it can offer to save a MOOF copy next to the image and load that instead
(Floppy > Convert to MOOF).

Once the image file is picked, one function decides what it can of the load
(`floppy_load_options()`, which holds the rules of write protection and writeback) into a
`LoadFloppyParams`. The frontend asks what is left in one question, then sends the load. The
caller says how writeback is asked for (`WritebackRequest`): an image given on the command line
is loaded without questions, with writeback only if the setting is always.

## Save states

A Mac drive, a UniDisk 3.5, a Lisa's drive and the NeXT's drive are in a save state with their
disks: the floppy data, the title, and whether the disk is write-protected and has unsaved writes.
The image file isn't: the state may be loaded on another machine, or after the file has changed. So
a restored disk has no file, as a blank disk, and no writeback: a restored state never writes to an
image the user didn't name. "Save as..." gives the disk a new file. A DiskCopy 4.2 or 2IMG file is
then written with a new header.

The disks out of their drives with unsaved writes are in the save state too
(`FloppyManager::list_kept_disks()`): the kept list, and the last ejected disks with writes.
They come back in the kept list, with no file. A last ejected disk with no such writes isn't in
the state. The disks the floppy manager held before the restore are dropped.

The floppy manager numbers the next blank disk past the blank disks of the state.
