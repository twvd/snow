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
  (`FloppySectorData`).
- **Parse**: turn the bytes of an image into floppy data. A parser reads one image format.
- **Track, bit cell, sector**: a disk turns under the drive's head, and each turn of a track is
  a stream of bit cells, as the controller reads them. On a formatted track, the cells encode
  sectors: the blocks of data the guest's operating system reads and writes, 512 bytes on a Mac
  disk. GCR and MFM are the two ways the cells encode the sectors: GCR on 400K and 800K Mac
  disks, MFM on 1.44MB disks.
- **Encode**: turn sectors into the bit cells of tracks, as a drive would format and write them.
- **Writeback**: the guest's writes go back to the image the disk came from, while the guest uses
  the disk. It is off unless the user turns it on.

## The floppy crate

The `floppy` crate holds what isn't tied to a drive:

- **`FloppyBitData`**: floppy data as the bits of its tracks. Each track holds bit cells, or the
  flux transitions of a track read from a flux image. It also holds the disk's type
  (`FloppyType`: 400K, 800K, 1.44MB), its title, its metadata, a write-protect flag and a dirty
  flag, set by a write and cleared by a save.
- **`FloppySectorData`** (`sectors.rs`): floppy data as the data of its sectors, in logical
  order, with the tags of a GCR disk, its type, its title, and whether its image says it is
  write-protected. It holds no bit cells, so what only the tracks hold, such as copy protection,
  isn't there. `encode()` turns it into a `FloppyBitData`: GCR for 400K and 800K disks, MFM
  (through the optional fluxfox library) for 1.44MB disks.
- **Parsers**, in `loaders/`: one type per image format, each a `FloppyImageLoader` that turns
  the bytes of an image into a `FloppyBitData`. The raw, DiskCopy 4.2 and 2IMG parsers first
  parse the image into a `FloppySectorData` (`RawImage::parse()`, `Diskcopy42::parse()`,
  `TwoImgData::to_sectors()`), then encode it. DART images are encoded as they are parsed.
  `Autodetect` finds the format of an image from its bytes and calls its parser.
- **Savers**: a `FloppyImageSaver` writes a `FloppyBitData` into an image. Only MOOF has one, so
  a disk can only be saved as MOOF.
- **Image files** (`files.rs`): `files::load()` reads an image file and gives two things: the
  floppy data, as a `FloppyData` (`Bits` or `Sectors`, the form the image stores), and an
  `ImageFile`, the object that stands for the file from then on. `ImageFile` is a trait with one
  type for each format: `MoofFile`, `Dc42File`, `RawFile`, `TwoImgFile`, and `ReadOnlyFile` for
  the formats Snow only reads. The object knows the file's path and format, says whether Snow
  can save to it (`can_save()`), and saves floppy data to it (`save()`). A save writes a
  temporary file next to the image, then renames it over the image, so a crash in the middle
  leaves the old image whole. An image reached through a symbolic link is saved in the file the
  link points to, and the link stays; the image keeps its permissions. Only a `MoofFile` saves,
  and only when no track holds flux transitions.

| Format | Parsed from | Saved |
| --- | --- | --- |
| MOOF | Bit cells, or flux | Yes |
| WOZ, A2R, PFI, PRI, Bitfile, fluxfox formats | Bit cells, or flux | No |
| DiskCopy 4.2, raw, 2IMG (ProDOS order) | A `FloppySectorData`, encoded into tracks | No |
| DART | Sectors, encoded into tracks | No |

## The drives

### The Mac's drives

The 400K, 800K and SuperDrive drives sit on the connectors of the IWM or SWIM, the Mac's floppy
controller. The controller reads and writes the bit cells of the disk, one at a time, as the
disk turns. A call through a trait for each bit would be too slow, so the drive hands the
controller a struct, `FloppyStream` (`core/src/mac/swim/stream.rs`), which holds the drive's
disk. The disk is a `FloppyBitData`, in line in the stream: reading a bit follows no pointer.
An empty drive holds no disk.

A Mac drive does its own file work:

- **Loading**: `FloppyFunction::load()` reads the image with `files::load()`, encodes sectors
  into tracks, and inserts the floppy data. The drive keeps the `ImageFile` while the disk is in.
  A disk already in the drive is ejected first.
- **Write-protect**: a disk is write-protected when the user mounts it so, when its image says
  so (a WOZ header, a locked 2IMG), or when it has flux tracks, which can't be written. The drive
  reads this once at insert. It then records nothing the guest writes to the disk.
- **Writeback**: only when the disk's `ImageFile` can save, and only when the user turns it on.
  The drive saves the disk to its image when its motor stops after a write, when the disk is
  ejected, and at once before the frontend ejects it or when the emulator quits.
- **Eject**: the drive hands the ejected disk to the emulator, which sends it to the frontend in
  the `FloppyEjected` event. The frontend keeps the last ejected disk of each drive, for
  "Re-insert last ejected floppy" and "Save last ejected image...".
- **Save**: "Save image..." writes the disk in the drive to a new MOOF image.

### The drives of the Apple IIe Card

The Apple IIe Card for the LC adds two kinds of drive, on its own bus (`Floppy:PDS_LC.0`):

- **The UniDisk 3.5** reads and writes 512-byte blocks, not bit cells. It loads its own images:
  a 2IMG image (whose header can lock the disk), or a raw one, which it keeps as the bytes of
  the file. The guest's writes change those bytes, but the drive never saves them: there is no
  writeback, and an ejected disk is gone.
- **The 5.25" Disk II drive** reads the bit cells of a 5.25" disk. Its head stops on
  quarter-tracks, and each disk has its own bit rate, so its floppy data is its own type,
  `DskImage` (`core/src/mac/maclc/pds_iie/disk.rs`), built from a .dsk, .do, .po, 2IMG or WOZ
  image. It never writes.

Neither is in save states: the user inserts the disk again after loading a state.

## The frontend

The frontend asks a drive to load an image, eject its disk, or save it, through
`FloppyFunction`. After a load it offers writeback for a MOOF image, as the user chose in
Floppy > Writeback (ask, always, never). For an image it can't write back, it can offer to save a
MOOF copy next to the image and load that instead (Floppy > Convert to MOOF).

## Save states

A Mac drive is in a save state with its disk: every track of its floppy data. The disk's image
and its writeback setting are not: after a restore, the disk is the same, but writeback is off
and nothing ties it to its image. So a restored state never writes to an image.
