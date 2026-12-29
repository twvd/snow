# The Apple IIe Card

The Apple IIe Card is an expansion card for the Macintosh LC family. It turns the Mac into an
enhanced Apple IIe: the card has the Apple IIe's processor and memory, and the Mac plays its screen,
keyboard, mouse, sound, clock, printer and hard disk.

This document describes how the card works, seen from both sides: the registers that the Mac's
software uses, and the machine that Apple II software sees. The first two sections explain what the
parts are and how they work together. The sections after that are the reference: every register,
bit, trap and timing that is known.

- [1. Overview](#1-overview)
- [2. How it works](#2-how-it-works)
- [3. The slot](#3-the-slot)
- [4. The host registers](#4-the-host-registers)
- [5. The card's memory](#5-the-cards-memory)
- [6. The firmware](#6-the-firmware)
- [7. Running the 65C02](#7-running-the-65c02)
- [8. Traps](#8-traps)
- [9. Host calls](#9-host-calls)
- [10. Interrupts](#10-interrupts)
- [11. Disks and the game port](#11-disks-and-the-game-port)
- [12. Virtual slots](#12-virtual-slots)
- [13. The display](#13-the-display)
- [14. Starting the card](#14-starting-the-card)
- [15. The self-test of IIe Startup](#15-the-self-test-of-iie-startup)
- [16. What Apple II software notices](#16-what-apple-ii-software-notices)
- [17. What isn't known](#17-what-isnt-known)
- [Sources](#sources)

### Where the facts come from

Apple never published how the card works inside. Each fact is marked with its source:

| Mark | Source |
|---|---|
| **[HW]** | Measured on a real card, with test programs that run their own 65C02 code on it. The card was tested in an LC III. The tests that were also run in an LC 475 gave the same results. The slot decoding was measured on an LC II as well. |
| **[SW]** | What Apple's software does with the card: the IIe Startup application, its self-test, and the firmware it loads into the card. |
| **[INF]** | Inferred: it fits the facts, but nothing proves it. |
| **[OPEN]** | Not known. |
| **[DN]** | Apple's developer notes for the Macintosh LC, LC II and LC III |
| **[TIL]** | Apple Tech Info Library 6571, *Apple IIe Card: Hardware Specifications*, and the card's data sheet |
| **[TN]** | Apple II Technical Notes: IIe #10, Misc #7, AIIE #6 |
| **[ATN]** | Apple II Technical Notes: SmartPort #2, #4, #7, #8 and UniDisk 3.5 #1-#5 |
| **[TRM]** | *Apple IIe Technical Reference Manual* |
| **[GSFW]** | *Apple IIGS Firmware Reference*, SmartPort chapter |
| **[MG]** | M.G.'s Apple //e Card notes: experiments on a real card |
| **[UD]** | Eric Smith's annotated disassembly of the UniDisk 3.5's firmware |
| **[DEV]**, **[BMOW]** | SmartPort devices of others: FujiNet and SmartportSD; Big Mess o' Wires |
| **[BOARD]** | A photo of the card: the names printed on its chips and on the board |
| **[IWM]** | Apple's specification of the IWM, rev. 19 |
| **[MAME]**, **[WOZ]**, **[WP]** | The MAME emulator; the WOZ disk image reference; Wikipedia |

The addresses and links are in [Sources](#sources). Hexadecimal numbers start with `$`. Bit 0 is the
lowest bit.

## 1. Overview

### What is on the card

```text
        Macintosh LC                           Apple IIe Card
 ┌────────────────────────┐      ┌─────────────────────────────────────────┐
 │ CPU, RAM, video        │      │              ┌───────────────┐          │
 │                        │ PDS  │              │    Gemini     │          │
 │ IIe Startup:           │ slot │ host         │               │  ┌─────┐ │
 │  draws the screen,     │<────>│ registers <─>│ IIe switches, │<>│65C02│ │
 │  answers the keyboard, │      │              │ memory map,   │  └─────┘ │
 │  mouse, sound, clock,  │      │              │ traps, reset, │          │
 │  serial ports,         │      │ declaration  │ interrupts    │          │
 │  hard disk volumes     │      │ ROM          └─┬───────┬───────┬─┘      │
 └────────────────────────┘      │                │       │       │        │
                                 │   ┌────────────┴┐  ┌───┴───┐ ┌─┴───┐    │
                                 │   │ 256 KB RAM  │  │ NE558 │ │ IWM │    │
                                 │   └─────────────┘  │ timers│ └─┬───┘    │
                                 │                    └───┬───┘   │        │
                                 │              game port │       │ disks  │
                                 │                      ┌─┴───────┴─┐      │
                                 └──────────────────────┤  26 pins  ├──────┘
                                                        └─────┬─────┘
                                                              │ Y-cable
                                                   ┌──────────┴─────────┐
                                            game connector       disk connector
                                           paddles, joystick      UniDisk 3.5,
                                                                  5.25" drives
```

- The **65C02** is the Apple IIe's processor. It runs at 1.02 MHz, or at 1.98 MHz in the card's fast
  mode.
- The **Gemini** is Apple's custom chip. It does what the Apple IIe's own chips do: it decides which
  memory the 65C02 sees, and it has the Apple IIe's *soft switches*, the addresses in
  `$C000`-`$C0FF` that turn something on or off when a program reads or writes them. It also
  connects the 65C02 to the Mac. It is said to be a modified Mega II [WP], the chip that holds most
  of an Apple IIe inside an Apple IIGS.
- The **256 KB of RAM** hold the Apple IIe's 128 KB of memory, and the firmware that the Mac loads.
- The **IWM** (Integrated Woz Machine) is the disk controller, the same chip as in the Apple IIc and
  the first Macs. It drives real Apple II drives.
- The **game port** has the paddles, the joystick and their buttons. An **NE558**, a chip with four
  timers, measures the position of the paddles. The 65C02 reads the timers and the buttons at
  `$C061`-`$C067` ([11.4](#114-the-game-port)), not through the IWM. The disks and the game port
  only share the card's 26-pin connector, which a Y-cable splits. [BOARD]
- The **declaration ROM** identifies the card to the Mac, as on a NuBus card.
- A 14.318 MHz crystal clocks the Apple IIe side of the card. [BOARD][HW]
- A 17.2349 MHz oscillator gives the Mac a pixel clock for a screen of 560 × 384 pixels, twice the
  Apple IIe's 280 × 192 in both directions. [WP]

The card has **no Apple IIe ROM and no video output**. The Mac copies the firmware into the card's
RAM, and draws the Apple IIe's screen itself.

### Who does what

| Part of the Apple IIe | Done by |
|---|---|
| Processor, memory, soft switches | the card |
| 5.25" drives and the UniDisk 3.5 | the card's IWM, run by the 65C02 |
| Joystick, paddles and their buttons | the card |
| Screen | the Mac, which the card tells of each change |
| Keyboard | the Mac gives the key code to the card |
| Mouse, speaker, clock, serial ports, AppleTalk | the Mac, which the card asks each time |
| ProDOS volumes on the Mac's hard disk, memory expansion card | the Mac, the same way |

The program that does the Mac's part is Apple's **IIe Startup**. It fills the Mac's screen, and the
Mac's other applications are suspended while the Apple IIe runs. [WP]

### Terms

- **Host:** the Mac, with the software that runs the card.
- **Host registers:** 64 bytes on the card that only the Mac sees, through which it controls the
  card.
- **Slinky:** the Mac's window into the card's RAM: an address register, and data registers that
  move to the next address by themselves. It is named after Apple's Memory Expansion Card for the
  Apple II, which works that way and had the same nickname.
- **Trap:** the card stops the 65C02 in the middle of a bus cycle and tells the Mac about that
  cycle. The 65C02 goes on when the Mac lets it.
- **Ack:** the Mac's write that releases a trapped 65C02.
- **Main and aux:** the two 64 KB halves of the Apple IIe's memory. The 65C02 has 64 KB of
  addresses, and soft switches choose which half it sees.
- **Upper main and upper aux:** the other 128 KB of the card's RAM. Upper main holds the firmware.
- **Language card:** the 16 KB of RAM that can take the place of the Apple IIe's ROM at
  `$D000`-`$FFFF`. That is 12 KB of addresses: there are two *banks* of 4 KB for `$D000`-`$DFFF`,
  bank 1 and bank 2. Main and aux each have a language card.
- **Main firmware, D1, D2:** three images of 16 KB in upper main, for what the 65C02 reads at
  `$C000`-`$FFFF`. The main firmware is the Apple IIe's ROM. D1 and D2, the *alternate* firmware,
  hold code that Apple II programs don't see.
- **Slot:** an expansion slot of the Apple IIe, 1 to 7. The Apple IIe Card has no such connectors.
  It and the Mac make it look as if there were a card in each slot. Slot n has a page (256 bytes) of
  firmware at `$Cn00` and 16 I/O addresses at `$C080` + n × 16. All slots share the 2 KB at
  `$C800`-`$CFFF`.
- **Host call:** the two bytes `$02 nn` in a 65C02 program, with which the firmware asks the Mac for
  service number `nn`.
- **Display pages:** the parts of main and aux that the Apple IIe can show: text page 1 at
  `$0400`-`$07FF`, text page 2 at `$0800`-`$0BFF`, hi-res page 1 at `$2000`-`$3FFF`, hi-res page 2
  at `$4000`-`$5FFF`. A *store to the screen* is a 65C02 write to one of them.

## 2. How it works

### The Mac loads the Apple IIe's memory

The Mac writes an address to the host register `$1C`, then data to register `$10`. Each write goes
to the card's main memory at that address, and the address goes up by one. Register `$11` does the
same for aux memory. A 16-bit write to `$10` writes both at once, the high byte to main and the low
byte to aux. While bit 3 of register `$0D` is set, `$10` and `$11` reach upper main and upper aux
instead.

This window, the Slinky, works while the 65C02 runs, so the Mac can look at the Apple IIe's memory
at any time.

### The Mac starts and stops the 65C02

Register `$20` holds the 65C02 in reset, starts it, and interrupts it. It can also make the 65C02
stop at every bus cycle, and the Mac then lets it do one cycle at a time.

### The card tells the Mac what the Apple IIe does

Most accesses of the 65C02 need no help: memory, the soft switches that choose memory, the keyboard
and the disk controller are all on the card. For the rest, the card **traps**:

1. The 65C02 reads or writes an address that the Mac must know about.
2. The card stops the 65C02 during that access. Register `$01` shows a code for the type of access,
   `$04` the address, and `$0C` the byte that the 65C02 writes.
3. The Mac reads register `$01` again and again. When it isn't 0, the Mac does what the access asks
   for.
4. For a write, the Mac acks: it writes to `$0C`. For a read, it writes the answer to `$19`. The
   65C02 goes on.

The Apple II program only sees an access that took longer.

### Example: a letter on the screen

An Apple II program stores the character code `$C1`, an A, at `$0400`, the top left corner of the
text screen.

1. The card writes `$C1` to its main memory, as for any store. `$0400` is in the text page that is
   shown, so the card also traps: `$01` = `$02` (a store to text page 1), `$04` = `$0400`, `$0C` =
   `$C1`.
2. IIe Startup reads the three registers, and draws an A in the top left corner of the Apple IIe's
   screen, on the Mac's.
3. It writes to `$0C`, and the 65C02 goes on with the next instruction.

The card only traps stores to the display pages that the Mac chooses in register `$21`. IIe Startup
chooses the ones that are shown, and changes `$21` each time the program changes the display mode.

### Example: reading a byte from a virtual card

An Apple II program reads `$C0A0`, the first I/O address of the clock card in slot 2. There is no
real clock card.

1. The card traps: `$01` = `$09` (a read of a slot), `$04` = `$C0A0`. The 65C02 waits for a byte.
2. IIe Startup knows that slot 2 has its virtual clock card, and works out the byte that a real one
   would return.
3. It writes the byte to register `$19`. The 65C02 gets it as the result of its read, and goes on.

### The firmware asks the Mac for a service

Apple's version of the Apple IIe ROM contains *host calls*, such as `$02 $01` in the place of the
code that beeps. `$02` is not a useful instruction on a 65C02. When the 65C02 fetches a `$02` as an
instruction, the card interrupts it, and makes the interrupt handler in the alternate firmware
visible to it. That handler stores the 65C02's registers in `$C078`-`$C07C` and the service number
in `$C07D`. Those addresses trap, so the Mac gets every value. It does the service, and can give the
65C02's registers new values.

### Disks

The 65C02 reads and writes real drives itself, through the IWM, with the same code as on an Apple
IIe. This code relies on the number of cycles that its instructions take, so nothing may delay it.
While the drive's motor is on, the card therefore runs the 65C02 at its normal speed, and doesn't
stop it for stores to the screen. When the motor goes off, the Mac draws what has changed in the
meantime.

Disks that aren't real, such as a ProDOS volume in a file on the Mac's hard disk, belong to virtual
cards: each access to the I/O addresses of such a card traps.

## 3. The slot

The card sits in the processor-direct slot of the LC family, which the Mac treats as NuBus slot $E.
It fits the LC, LC II, LC III, Color Classic, LC 475 and others with that slot. IIe Startup needs
24-bit addressing and System 6.0.8 to 7.5.5. [WP][DN]

### /FC3 chooses between the registers and the ROM

The slot has the address lines A0-A27 and A31, and a line named **/FC3**. [DN] This line decides
whether the Mac sees the declaration ROM or the host registers. It never sees both: [HW]

| /FC3 | The card shows | Writes |
|---|---|---|
| high | the declaration ROM | are ignored, without a bus error |
| low | the host registers, where A23-A20 = `$E` | go to the registers |

**/FC3 follows bit 3 of port B of VIA 2** (the pseudo-VIA in the LC family's chips): bit set, line
high; bit clear, line low. This was measured on an LC II, an LC III and an LC 475. The bit is an
ordinary output. Neither the CPU's addressing mode nor the address of an access changes it. [HW]

The whole port reads `$4F` with bit 3 set and `$47` with it clear on the LC II, and `$3F` and `$37`
on the LC III. On the LC III, neither writes nor headphones in the sound jack change bits 4-7. [HW]

Software has to clear the bit to reach the registers. The LC's system software does it when it
switches the Mac to 24-bit addressing. On Macs with a 68030 or 68040 the system doesn't clear the
bit. While IIe Startup runs there, it patches the system routine that switches the addressing mode,
so that the routine also sets and clears the bit. [SW]

This is also why IIe Startup fails in 32-bit mode: nothing clears the bit there, so it finds the
declaration ROM where it expects registers. The card itself has no such limit. With the bit held
clear, its registers work in 32-bit mode, on the LC III and the LC 475. [HW]

### Addresses

| Mac | /FC3 high | /FC3 low |
|---|---|---|
| LC II (V8 chip) | ROM wherever A31 = 1. Bus error at `$40E00000`-`$7EExxxxx`. | The V8 ignores A31, and decodes A23-A0 only. Registers at any `$xxExxxxx`. |
| LC III (Sonora), LC 475 (PrimeTime) | ROM in all of `$FExxxxxx` and in the super slot, `$Exxxxxxx` | Registers at the addresses of these ranges with A23-A20 = `$E`. Bus error at their other addresses. The Mac's RAM, ROM and video memory stay where they are. |

[HW]. The developer notes give the rule for the slot's select signal as /FC3 low with A23-A20 =
`$E`, or /FC3 high with a slot address. [DN]

So `$FEE00000` reaches the registers on all three, while /FC3 is low. Software in 24-bit mode
reaches the slot with these addresses:

- On the LC, `$E00000`-`$EFFFFF` is the slot. [DN]
- The memory maps of the LC II and LC III send `$E00000`-`$EFFFFF` to `$FE000000`-`$FE0FFFFF`. [DN]
  Only the declaration ROM can be read there: with /FC3 low, the card doesn't answer at A23-A20 = 0.
  The same memory maps send `$FC0000`-`$FFFFFF` somewhere else: on the LC III and the LC 475 to
  `$FEE00000`, the registers. On the LC II, a read of `$FC0000` gives a bus error while /FC3 is
  high, so the address it becomes has A31 = 0. [HW][INF]

IIe Startup finds the card with the Slot Manager, by a resource in the declaration ROM. Then it uses
`$FEE00000` or `$50FC0000` as the base of the registers. The second is for 24-bit mode, where the
upper byte doesn't count: it is `$FC0000`. [SW]

### The declaration ROM

The chip is a PROM of 256 × 8 bits. [BOARD] The Mac reads 128 different bytes, at consecutive
addresses, and these repeat through the whole range of the ROM. The board resource has the name
"Apple IIe Emulator" and the board ID `$002F`. There is one more resource, of category 10 and type
21, named `CPU_AppleII_AppleIIe_DblExp`, which IIe Startup looks for. The length and the checksum in
the ROM's format block are 0. [HW][SW]

## 4. The host registers

The registers take 64 bytes. The card doesn't decode A19-A6, so they repeat every 64 bytes. The port
is 16 bits wide: the Mac makes two 16-bit accesses of a 32-bit one. The card doesn't decode A1
either, so `$02` is the same register as `$00`, `$12` the same as `$10`, and both halves of a 32-bit
access go to the same register. [HW]

| Register | Read | Write |
|---|---|---|
| `$00` | a leftover byte, see below. It isn't always 0, so a 16-bit read of `$00` isn't the same as a read of the code in `$01`. | bus error |
| `$01` | **trap code**, 0 = no trap ([8](#8-traps)) | bus error |
| `$04`, `$05` | **trap address**, high byte first. A read of either also lets go of a recorded store ([8.5](#85-while-the-motor-is-on)). | bus error |
| `$08` | **display switches** (below) | bus error |
| `$09` | bit 7 = 1: the 65C02 has not yet cleared the last key with `$C010` | bus error |
| `$0C` | **trap data**: the byte of a trapped write. At a trapped read: the byte that the 65C02 gets if the Mac doesn't give another one ([8.3](#83-answering)). | any value: **ack**, the 65C02 goes on |
| `$0D` | control register, as written | [4.1](#41-control-register-0d) |
| `$10`, `$11` | **Slinky** data, main and aux ([5.2](#52-the-slinky)) | the same |
| `$14`-`$17` | bus error | bus error |
| `$18` | as written | **key code**, bit 7 set: a new key |
| `$19` | as written | **answer** to a trapped read: the byte for the 65C02, which then goes on |
| `$1C` | Slinky address, 16 bits. It shows the next address to use. | 16 bits, or its high byte alone. A byte write to `$1D`: bus error. |
| `$20` | control register, as written | [4.2](#42-control-register-20) |
| `$21` | trap enables, as written | [4.3](#43-trap-enables-21) |
| `$24`-`$3F` | bus error | bus error |

[HW]

`$00` always reads a leftover byte, and `$04`, `$05` and `$0C` do while no trap is pending. These
bytes come from earlier bus cycles of the card. While the 65C02 runs, they change all the time. [HW]

**Display switches, `$08`**: [SW][HW]

| Bit | 7 | 6 | 5 | 4 | 3 | 2 | 1 | 0 |
|---|---|---|---|---|---|---|---|---|
| | ALTCHAR | TEXT | HIRES | AN3 | 80COL | MIXED | PAGE2 | 80STORE |

A bit is 1 while the switch is on. AN3 is annunciator 3: double hi-res is possible while it is off.
All bits are 0 after a reset.

### 4.1 Control register `$0D`

| Bit | Meaning | |
|---|---|---|
| 7 | 1 while a key is down. The 65C02 reads it in bit 7 of `$C010`. | [SW] |
| 6 | Vertical blanking. The 65C02 reads it in bit 7 of `$C019`. The card has no video, so the Mac changes this bit itself. | [SW] |
| 5 | No effect found | [HW] |
| 4 | **Firmware write enable**: the 65C02 can write to the firmware it sees at `$C100`-`$FFFF` ([6.3](#63-writing-to-the-firmware)) | [HW] |
| 3 | **The Slinky reaches upper main and upper aux** instead of main and aux | [SW] |
| 2 | **The 65C02's aux memory is upper aux** instead of aux, wherever the switches choose aux: zero page, stack, `$0200`-`$BFFF` and language card, for reads and writes. Stores to the display pages of upper aux trap with the codes for aux. | [HW] |
| 1-0 | A tag that the card copies into bits 7-6 of every trap code. The Mac can give each display mode its own set of trap handlers with it. | [SW] |

### 4.2 Control register `$20`

| Bit | Meaning | |
|---|---|---|
| 7 | **Run**: 0 = the 65C02 is in reset | [SW][HW] |
| 5 | **Interrupt** (IRQ) to the 65C02, while set | [SW][HW] |
| 4 | **Motor on**. The Mac sets and clears it, the card doesn't. While it is 1, stores to the screen don't stop the 65C02: the card records them ([8.5](#85-while-the-motor-is-on)) | [HW] |
| 3 | **Free run**: 1 = the 65C02 only stops at traps, 0 = it stops at every bus cycle ([7.2](#72-stopping-and-stepping)) | [HW] |

IIe Startup stops the 65C02 by writing `$0802` as 16 bits: `$20` = `$08`, `$21` = `$02`. [SW]

### 4.3 Trap enables `$21`

| Bit | Enables traps on | |
|---|---|---|
| 7 | stores to hi-res page 1, `$2000` | [HW] |
| 6 | stores to hi-res page 2, `$4000` | [HW] |
| 5 | stores to text page 1, `$0400` | [HW] |
| 4 | stores to text page 2, `$0800` | [HW] |
| 3 | stores to the aux side of the text pages that bits 5-4 enable | [HW] |
| 2 | stores to the aux side of the hi-res pages that bits 7-6 enable | [HW] |
| 1 | reads and writes of `$C060`-`$C067` (buttons and paddles) | [HW] |
| 0 | no effect found | [HW] |

Bit 3 does nothing unless bit 5 or 4 is set, and bit 2 nothing unless bit 7 or 6 is set. With `$21`
= `$28`, for example, stores to `$0400` trap in both main and aux, as 80-column text needs. Lo-res
graphics use the text pages.

### 4.4 Access times

Measured on an LC III, with a 25 MHz 68030, in a loop that repeats one instruction. The times are
those from one instruction to the next, so they are a little longer than the bus cycle itself: [HW]

| Access | Time |
|---|---|
| read `$01`, `$04`, `$08` | 0.74 µs |
| read `$0C`, `$1C`, `$20` | 0.46 µs |
| read `$10`, `$11`, 8 or 16 bits | 1.04 µs |
| write `$0C`, `$18`, `$1C` | 0.74 µs |
| write `$10`, 8 or 16 bits | 1.51 µs |
| read the declaration ROM, 8 bits | 0.59 µs |

A 32-bit access to `$10` takes about twice as long as a 16-bit one. The declaration ROM is 8 bits
wide, so a 16-bit read takes 1.07 µs and a 32-bit one 1.99 µs. The times don't depend on whether the
65C02 runs, nor at which speed.

## 5. The card's memory

### 5.1 The 256 KB

| Area | How the Slinky reaches it | Contents |
|---|---|---|
| main | `$0D` bit 3 = 0, register `$10` | the Apple IIe's main memory |
| aux | `$0D` bit 3 = 0, register `$11` | the Apple IIe's aux memory |
| upper main | `$0D` bit 3 = 1, register `$10` | the firmware ([6](#6-the-firmware)) |
| upper aux | `$0D` bit 3 = 1, register `$11` | The 65C02 only sees it while `$0D` bit 2 is set. IIe Startup fills it with zeros and doesn't use it after its self-test. |

The four areas of 64 KB don't overlap. [HW][SW]

In main and aux, the 65C02's `$0000`-`$BFFF` is at the same address. The last 16 KB are the language
card: [HW]

| Address in main or aux | What the 65C02 sees there |
|---|---|
| `$C000`-`$CFFF` | `$D000`-`$DFFF`, bank 2 |
| `$D000`-`$DFFF` | `$D000`-`$DFFF`, bank 1 |
| `$E000`-`$FFFF` | `$E000`-`$FFFF` |

### 5.2 The Slinky

A 16-bit access to `$10` reads or writes two bytes, both at the address in `$1C`: the high byte in
main, the low byte in aux. An 8-bit access reads or writes one of them: `$10` for main, `$11` for
aux. Either way, the address in `$1C` then goes up by one. A 32-bit access to `$10` is two 16-bit
ones, so the address goes up by two. [HW][SW]

At normal speed, these accesses don't slow the 65C02 down. In fast mode they do: while the Mac reads
`$10` without a pause, the 65C02 runs at about 1.54 MHz instead of 1.98. [HW]

### 5.3 What the 65C02 sees

The Gemini has the enhanced Apple IIe's memory switches, with their standard meaning. [TRM] Only
80STORE, 80COL and ALTCHAR trap: they also change the display. [HW]

A write of any value to one of these addresses sets the switch:

| Address | Switch | Effect |
|---|---|---|
| `$C000`/`$C001` | 80STORE off/on | on: PAGE2 chooses main or aux for the display pages, see below |
| `$C002`/`$C003` | RAMRD off/on | `$0200`-`$BFFF` is read from main/aux |
| `$C004`/`$C005` | RAMWRT off/on | `$0200`-`$BFFF` is written to main/aux |
| `$C006`/`$C007` | INTCXROM off/on | off: `$C100`-`$CFFF` is the slots' firmware. On: it is the internal firmware, the part of the Apple IIe's own ROM at these addresses. |
| `$C008`/`$C009` | ALTZP off/on | zero page, stack and language card are in main/aux |
| `$C00A`/`$C00B` | SLOTC3ROM off/on | `$C300`-`$C3FF` is the internal firmware/the firmware of slot 3 |
| `$C00C`-`$C00F` | 80COL, ALTCHAR | display only |

With **80STORE on**, PAGE2 doesn't choose what is displayed. It chooses the memory instead, for
reads and writes, whatever RAMRD and RAMWRT say: `$0400`-`$07FF` is aux while PAGE2 is on, and so is
`$2000`-`$3FFF` if HIRES is on too. The 80-column firmware writes the even columns to aux this way,
and the odd ones to main. `$0800`-`$0BFF` and `$4000`-`$5FFF` are not affected. [TRM]

Reads return a state in bit 7, and the last key code in bits 6-0:

| Address | Bit 7 = 1 |
|---|---|
| `$C000` | there is a new key |
| `$C010` | a key is down (`$0D` bit 7). The read also clears bit 7 of `$C000`. |
| `$C011` | language card: bank 2 is chosen |
| `$C012` | reads of `$D000`-`$FFFF` see the language card, not the firmware |
| `$C013`, `$C014` | RAMRD, RAMWRT on |
| `$C015` | INTCXROM on: internal firmware |
| `$C016` | ALTZP on |
| `$C017` | SLOTC3ROM on |
| `$C018` | 80STORE on |
| `$C019` | `$0D` bit 6 |
| `$C01A`-`$C01F` | TEXT, MIXED, PAGE2, HIRES, ALTCHAR, 80COL on |

`$C02B` reads back as written ([6.2](#62-choosing-the-firmware)), and bit 7 of `$C060`-`$C067` is a
button or a paddle timer ([11.4](#114-the-game-port)). Every other address in `$C000`-`$C07F` that
doesn't trap returns the last key code too. [HW][MG]

**Language card:** `$C080`-`$C08F` choose its bank for `$D000`-`$DFFF`, and whether reads of
`$D000`-`$FFFF` see the language card or the firmware. They also allow or forbid writes to the
language card: two **reads** in a row of an odd address in this range allow them. One read isn't
enough, and two writes aren't either. [TRM][HW]

### 5.4 After a reset

All the memory switches are off. The 65C02 sees main memory, the slots' firmware at `$C100`-`$C7FF`,
except for `$C300`-`$C3FF`, which is the internal firmware, and the main firmware at
`$D000`-`$FFFF`. The language card's bank 2 is chosen. `$C02B` is 0, and the display switches are
off. The 65C02 takes its reset vector from the main firmware. [HW][TRM]

## 6. The firmware

### 6.1 Upper main

| Upper main address | The 65C02 sees it at | Contents |
|---|---|---|
| `$0000`-`$3FFF` | `$C000`-`$FFFF` | **main firmware**: Apple's enhanced Apple IIe ROM, with changes |
| `$4000`-`$7FFF` | `$C000`-`$FFFF` | **D1**, alternate firmware |
| `$8000`-`$BFFF` | `$C000`-`$FFFF` | **D2**, alternate firmware |
| `$C100`-`$C7FF` | `$C100`-`$C7FF` | the slots' pages, 256 bytes each |
| `$C000` + n × `$800` | `$C800`-`$CFFF` | the 2 KB of slot n ([6.4](#64-the-c800-space)) |

[HW][SW]. The Mac loads all of upper main through the Slinky before it starts the 65C02.

D1 and D2 hold the code that handles interrupts and host calls, and code for virtual cards. [MG][SW]

Programs can recognise the card by three bytes of its firmware: `$06` at `$FBB3` and `$E0` at
`$FBC0`, as on any enhanced Apple IIe, and **`$02` at `$FBDD`**, which only this card has. `$FBBE`
holds the version of the firmware. [TN]

### 6.2 Choosing the firmware

| Address | Effect of a read or a write |
|---|---|
| `$C028` | the main firmware |
| `$C029` | the alternate firmware: D1, or D2 if `$C02B` bit 3 is set |

The value written doesn't matter. [HW] The choice is for `$D000`-`$FFFF`, and for `$C100`-`$CFFF`
where the internal firmware shows. During an NMI, a part of the alternate firmware shows whatever
the choice is ([10](#10-interrupts)).

**`$C02B`** reads back as written, all 8 bits. A reset clears it.

| Bit | Meaning | |
|---|---|---|
| 7-4 | **No effect found.** Apple's firmware sets and clears them. Tests with the bits set one by one and together found no change in the traps, the `$C0xx` page, interrupts, the memory that stores go to, and the speed. | [HW] |
| 3 | `$C029` shows D2 instead of D1 | [HW] |
| 2 | fast mode ([7.1](#71-clock)) | [HW][TN] |
| 1 | the head select signal for a 3.5" drive | [MG] |
| 0 | the select signal for a 3.5" drive, active low | [MG] |

### 6.3 Writing to the firmware

The firmware is write-protected until the Mac sets `$0D` bit 4. While the bit is set, a store to
`$C100`-`$FFFF` changes the firmware that the 65C02 reads at that address: the chosen firmware at
`$D000`-`$FFFF`, the slot's page or the internal firmware at `$C100`-`$C7FF`, and at `$C800`-`$CFFF`
the 2 KB that show there ([6.4](#64-the-c800-space)). [HW]

Apple's alternate firmware keeps variables in the 2 KB of a slot, so it has to write there. It asks
the Mac for that with a write to `$C072`, which traps: `$5A` makes the Mac set `$0D` bit 4, and
`$00` makes it clear the bit. [SW][MG]

### 6.4 The `$C800` space

On an Apple IIe, all slots share the 2 KB at `$C800`-`$CFFF`. A card answers there after a read or
write of its page at `$Cn00`, until a read or write of `$CFFF`, which turns all cards off.

On the card: [HW]

- `$C800`-`$CFFF` shows the 2 KB of the slot whose page at `$Cn00` was last read or written.
- **A read or write of `$CFFF` doesn't change the slot.** After it, `$C800` still shows the 2 KB of
  the same slot.
- After a reset, until the first read or write of a slot's page, `$C800` shows the 2 KB of "slot 0",
  at upper main `$C000`.
- `$C800` shows the internal firmware while INTCXROM is on. It also does after a read or write of
  `$C300`-`$C3FF` with SLOTC3ROM off, until the next read or write of `$CFFF`. [TRM]
- Reads and writes of `$CFFF` trap, with a code that says whose 2 KB are chosen ([8.1](#81-codes)).

## 7. Running the 65C02

### 7.1 Clock

| | Clock | |
|---|---|---|
| Normal | 14.318 MHz / 14 = **1.0227 MHz** | Every cycle has the same length. The Apple IIe and IIGS make one cycle in 65 longer, the card doesn't. |
| Fast | 14.318 MHz / 7, less one cycle in 32 = **1.9815 MHz** | The missing cycles probably refresh the RAM, which is due every 15.6 µs. [INF] |

[HW]. `$C02B` bit 2 chooses fast mode. A cycle takes the same time whatever address the 65C02 uses.

**While the motor switch is on, the 65C02 runs at normal speed**, also in fast mode. This starts
with the access to `$C0E9` and ends with the access to `$C0E8`. The drive itself stays on for a
second longer, but the 65C02 is fast again at once. [HW]

After a reset, the main firmware reads `$C05C`, which traps, and writes the value to `$C02B`. The
Mac answers the read with bit 2 set if the user has chosen the fast speed in the Option Panel. [SW]

### 7.2 Stopping and stepping

While `$20` bit 3 is 0, the 65C02 stops at every bus cycle. Trap code `$01` says so, with the
address and the data of the cycle in `$04` and `$0C`. Each ack lets it do one cycle. [HW]

- Setting bit 3 doesn't let the 65C02 go on from the cycle where it is stopped. That takes one more
  ack.
- If another trap is pending when the Mac clears bit 3, `$01` keeps its code. After the ack, the
  65C02 stops at its next cycle with code `$01`.

IIe Startup uses this to change `$21` safely: it clears bit 3, writes `$21`, reads `$01`, sets bit
3, and handles the trap it read, if any. [SW]

### 7.3 Reset

The 65C02 is in reset while `$20` bit 7 is 0. But a 65C02 only notices the reset when it does a
cycle: [HW]

- If the 65C02 runs freely, clearing the bit and setting it again at once restarts it. This needs
  bit 3 to stay set. If bit 3 is cleared with the same write, the 65C02 first stops at a bus cycle,
  as in the next case.
- If it is stopped at a bus cycle, clearing and setting the bit does nothing. With an ack while the
  bit is 0, the 65C02 does the cycle that it needs to notice.

The soft switches go to their reset state at the same time ([5.4](#54-after-a-reset)).

Started with `$20` = `$80`, so with bit 3 clear, the 65C02 shows its whole reset sequence, one stop
per cycle: three reads whose value it ignores, three reads of the stack, then the reset vector at
`$FFFC` and `$FFFD`. All have code `$01`. The Mac acks until it sees `$FFFC`, then sets bit 3 and
acks once more: the 65C02 runs. [HW][SW]

At power on `$20` is 0, and `$01` reads `$01`. [HW]

## 8. Traps

### 8.1 Codes

Bits 7-6 of the code are the tag from `$0D` bits 1-0. Bits 5-0 are:

| Code | Access | |
|---|---|---|
| `$00` | no trap | |
| `$01` | any cycle, while `$20` bit 3 is 0 | [HW] |
| `$02`, `$0A` | store to text page 1, in main, in aux | [HW] |
| `$22`, `$2A` | store to text page 2, in main, in aux | [HW] |
| `$04`, `$0C` | store to hi-res page 1, in main, in aux | [HW] |
| `$24`, `$2C` | store to hi-res page 2, in main, in aux | [HW] |
| each of those + 1 | the same stores, while `$20` bit 4 is set ([8.5](#85-while-the-motor-is-on)) | [HW] |
| `$08`, `$09` | write, read of a slot's I/O, `$C090`-`$C0FF`. Not for the IWM at `$C0E0`-`$C0EF`: only its motor switch traps, with the codes `$38` and `$28`. | [HW] |
| `$10`-`$1F` | access to `$CFFF`: bit 0 is 1 for a read, bits 3-1 are the number of the chosen slot, **with the order of its bits reversed** | [HW] |
| `$20`, `$21` | write, read of an address in `$C000`-`$C07F` that traps ([8.2](#82-the-c000-c07f-page)) | [HW] |
| `$38` | read or write of `$C0E9`, motor on | [HW] |
| `$28` | read or write of `$C0E8`, motor off | [HW] |

For example, a read of `$CFFF` after the firmware of slot 4 ran gives code `$13`: 4 is `100` in
binary, reversed it is `001`. After slot 6 it is `$17`, and before any slot `$11`.

`$04` holds the whole address, `$C0A0` for example.

For a store to a display page, the code says main or aux after the memory that the store goes to.
Stores to the *screen holes*, the bytes of the display pages that are never shown (`$xx78`-`$xx7F`
and `$xxF8`-`$xxFF`), don't trap. [HW][TN] Reads of display pages don't trap either, so `INC $0400`
traps once, for its write. [HW]

### 8.2 The `$C000`-`$C07F` page

| Address | Reads trap | Writes trap |
|---|---|---|
| `$C000`, `$C001` (80STORE) | no | yes |
| `$C00C`-`$C00F` (80COL, ALTCHAR) | no | yes |
| `$C040`-`$C04F` | yes | yes |
| `$C050`-`$C05F` (display switches, annunciators) | yes | yes |
| `$C060`-`$C067` (buttons, paddles) | if `$21` bit 1 is set | if `$21` bit 1 is set |
| `$C070`-`$C07F` | yes | yes |
| all others | no | no |

[HW]

What IIe Startup does with them: [SW][MG]

- `$C05C`: the Option Panel's speed, in bit 2.
- `$C061`, `$C062`, `$C063`: the Open-Apple, Solid-Apple and Shift keys. If the key is down, IIe
  Startup answers with bit 7 set. If not, it acks without an answer, and the 65C02 reads the button
  on the game connector.
- `$C070`: nothing but an ack. The card starts the paddle timers by itself.
- `$C072`: the firmware write enable ([6.3](#63-writing-to-the-firmware)).
- `$C078`-`$C07C`, `$C07D`: the host calls ([9](#9-host-calls)).
- `$C07E`, `$C07F`: nothing.

"Restart IIe" uses the Open-Apple key. IIe Startup answers the first read of `$C061` after the reset
as if the key were down, and the firmware does a cold start.

### 8.3 Answering

- For a trapped write, the Mac acks: it writes any value to `$0C`.
- For a trapped read, the Mac writes the byte for the 65C02 to `$19`. No ack is needed.
- If the Mac **acks a read** and doesn't write to `$19`, the 65C02 gets the byte that the card
  itself puts on the bus: the last key code, with the state of the button in bit 7 for
  `$C061`-`$C063`. The Mac can see that byte in `$0C` during the trap. A value that was in `$19`
  before isn't used.
- A write to `$19` also releases a trapped write.

[HW]

A trap costs the 65C02 no cycle of its own. It goes on with its next cycle as soon as its clock
allows after the ack, half a cycle later on average. This was measured for `STA $C07D` and
`LDA $C074`, where the trap is at the last cycle of the instruction. [HW] It is probably the same for
a trap at another cycle. [INF]

A read of `$01` right after an ack probably still shows the old trap sometimes, until the 65C02's
next clock. In 11 of 48 runs of a test that acks 512 traps and polls `$01` at once after some of the
acks, the Mac counted more traps than the program had. 10 of the 11 were at normal speed. [HW][INF]
A test version of Snow that shows the old trap until the next clock makes the same kind of errors.
In Snow itself the trap is gone at once. The self-test of IIe Startup reads `$01` twice when it waits
for a trap, and doesn't use the first value. [SW]

### 8.4 One instruction, several traps

The card traps bus cycles, not instructions. Some 65C02 instructions read or write the memory
location they work on more than once. If that location is an address that traps, each of these bus
cycles is a trap of its own, with the same address in `$04`. For an address that traps on reads and
writes, such as `$C0F0`: [HW]

| Instruction | Traps, in order |
|---|---|
| `LDA $C0F0` | read |
| `STA $C0F0` | write |
| `INC $C0F0`, and all others that change a byte in memory: `DEC`, `ASL`, `TSB`... | read, read, write |
| `STA $C0F0,X` | read, write |
| `INC $C0F0,X`, `DEC $C0F0,X` | read, read, read, write |

- Of the instructions that change a byte, `INC`, `DEC`, `ASL` and `TSB` were measured, and `INC` with
  `,X`. The others are inferred. [HW][INF]
- The 65C02 ignores the byte of the extra reads. `INC $C0F0` uses the answer to its first read, and
  `INC $C0F0,X` the answer to its second.
- The first read of the last two rows only happens if adding X doesn't change the high byte of the
  address. `STA $BFF8,X` with X = `$F8` also writes to `$C0F0`, but has no read there.

### 8.5 While the motor is on

Code that reads or writes a disk relies on the number of cycles it takes, so stopping the 65C02
would break it. Two things keep stores to the screen from stopping the 65C02, and one of them is
enough: [HW]

- the motor switch of the IWM, from an access to `$C0E9` to one to `$C0E8`
- `$20` bit 4, which the Mac sets

**With `$20` bit 4 set, the card records one store at a time.** `$01` shows its code with bit 0 set,
`$04` its address and `$0C` its byte, until the Mac reads `$04`, `$05` or both. An ack doesn't clear
them. The card doesn't record the stores that the 65C02 does in the meantime. If the 65C02 stops at
another trap in the meantime, such as a slot access, `$01` shows that trap after the read of `$04`.
[HW]

- A recorded store stays through a reset. After the next start, `$01` shows it before the first trap
  of the reset sequence. [HW]
- While a recorded store hides the trap where the 65C02 is stopped, an ack or a write to `$19`
  releases the 65C02 all the same. `$01` goes on showing the store, so the Mac never sees that trap.
  IIe Startup relies on this when it stops the card: it clears `$20` bit 7 and acks, and doesn't read
  `$04` first. [HW][SW]

With the motor switch on and `$20` bit 4 clear, the card doesn't record stores to the screen at all.
[HW] With IIe Startup this doesn't happen: the access to `$C0E9` traps, and IIe Startup sets bit 4
before it acks. [SW]

IIe Startup expects to miss stores. While the motor is on, it only notes the lowest and the highest
address among the stores that it sees in each display page. When the motor goes off, it reads the
bytes between the two from the card's memory, with 504 bytes more on both sides, and draws them. The
screen therefore doesn't change while a disk runs. [SW][MG]

All other traps stop the 65C02 as usual, whether the motor is on or not. [HW]

## 9. Host calls

On a 65C02, `$02 nn` is an unused instruction of two bytes that does nothing. The card uses it to
call the Mac: [MG][SW][HW]

1. The Gemini sees the 65C02 fetch the opcode `$02`, and gives it a non-maskable interrupt (NMI).
   Twelve other unused opcodes were tried, and none of them does this.
2. The 65C02 takes the NMI vector from the alternate firmware ([10](#10-interrupts)). It points to a
   handler at `$D000`.
3. The handler stores A in `$C078`, X in `$C079`, Y in `$C07A`, P in `$C07B` and S in `$C07C`. Then
   it reads `nn` from the program that made the call, and stores it in `$C07D`. All these stores
   trap, so the Mac gets the values.
4. The Mac does the service at the trap of `$C07D`.
5. The handler loads the registers again, from the same addresses. These reads trap too, and the Mac
   answers with the old values or with new ones. `RTI` ends the call.

| `nn` | Used in | Service |
|---|---|---|
| `$00` | the self-test | none |
| `$01` | `$FBDD`, the bell | the Mac's beep |
| `$02` | `$FAB4`, the start | returns the startup slot: A = `$Cn` + 1 starts slot n, A = `$C8` looks in all |
| `$03` | `$FAC0`, the start | compares with the startup slot: the Mac returns the result in the flags (P), for the `BEQ` that follows |
| `$04` | `$FB63`, the title | draws the copyright message |
| `$05` | not known | not known |
| `$06` | `$FD78`, reading a line | translates the key code in A: Delete becomes the left arrow |
| `$07` | not known | not known |

[MG]

## 10. Interrupts

| | Source | Vector |
|---|---|---|
| NMI | the `$02` opcode | `$FFFA` of the **alternate** firmware, also while the main firmware is chosen or reads see the language card |
| IRQ | `$20` bit 5 | `$FFFE` of what the 65C02 sees at that time: the chosen firmware or the language card |
| BRK | the `BRK` instruction | the same |
| Reset | `$20` bit 7 | `$FFFC` of the main firmware |

[HW]. The alternate firmware is D1, or D2 if `$C02B` bit 3 is set.

**During an NMI, the 65C02 sees a part of the alternate firmware, also while the main firmware is
chosen.** In the tests, the vector and the code at `$D000`-`$D05D` came from the alternate firmware,
and the bytes at `$D100`, `$D1A0`, `$E000`, `$E1A0` and `$F1A0` from the chosen one. So the part is
probably the two pages `$D000`-`$D0FF` and `$FF00`-`$FFFF`. [HW][INF]

- This is also so while reads of `$D000`-`$FFFF` see the language card, in main or in aux. It was
  measured for `$FFFA`. [HW] The handler at `$D000` can only work if it holds for that page too.
  [INF] A host call is therefore possible from a program that uses the language card.
- This lasts until the `RTI`. A read or write of `$C028` doesn't end it.
- If the handler reads or writes `$C029`, the 65C02 sees the whole alternate firmware, and still
  does after the `RTI`.
- If the handler reads or writes `$C028`, the main firmware is chosen. The 65C02 sees it outside of
  the two pages at once, and everywhere after the `RTI`.

An IRQ doesn't change what the 65C02 sees. [HW] Apple's IRQ handler works whichever firmware is
chosen: all three have the same code at the address where it goes on, and that code ends with an
access to `$C028`. [SW]

The card doesn't change `$C02B` during interrupts. [HW]

## 11. Disks and the game port

The card's connector has 26 pins. A Y-cable splits it into a 19-pin disk connector and a 9-pin game
connector. [WP]

Apple supports two drives: the Apple 5.25 Drive (A9M0107) and the UniDisk 3.5. Up to two 5.25"
drives and one UniDisk can be chained. [TIL] The Mac's own SuperDrive is available too, through the
Mac.

### 11.1 The IWM

The IWM is at `$C0E0`-`$C0EF`, the I/O addresses of slot 6. Each address sets or clears one of eight
switches, with a read as well as with a write. The Disk II's firmware only uses reads.

| Address | Effect |
|---|---|
| `$C0E0`-`$C0E7` | phase lines 0 to 3: `$C0E0` clears phase 0, `$C0E1` sets it, `$C0E2` clears phase 1, and so on. The lines go to both drives, and the enabled drive moves its head. |
| `$C0E8`, `$C0E9` | motor off, on. These two also trap. |
| `$C0EA`, `$C0EB` | choose drive 1, 2 |
| `$C0EC`, `$C0ED` | clear, set Q6 |
| `$C0EE`, `$C0EF` | clear, set Q7 |

Q7 and Q6 choose the IWM's register. The access that changes Q6 or Q7 already uses the new register:
[MAME]

| Q7 | Q6 | Read | Write, at an odd address |
|---|---|---|---|
| 0 | 0 | data | |
| 0 | 1 | status: bit 7 = sense line, bit 5 = a drive is enabled, bits 4-0 = mode | |
| 1 | 0 | handshake: bit 7 = ready for a byte, bit 6 = no underrun | |
| 1 | 1 | `$FF` | mode while no drive is enabled, **data to the disk while one is** |

The sense line is an input from the drive. It reads 1 with nothing connected. [HW]

**Clock.** The IWM runs at 14.318 MHz / 2 = 7.159 MHz, whatever the speed of the 65C02. The length
of a bit follows from the mode: [HW]

| Mode bit 4 (8 MHz clock) | Mode bit 3 (fast) | Clocks for a bit | Time |
|---|---|---|---|
| 0 | 0 | 28 | 3.91 µs |
| 0 | 1 | 14 | 1.96 µs |
| 1 | 0 | 32 | 4.47 µs |
| 1 | 1 | 16 | 2.23 µs |

28 clocks of the IWM are exactly 4 cycles of the 65C02 at normal speed, so a byte takes 32 cycles.
Apple II disk code depends on this: it writes a byte every 32 cycles without asking the IWM. This is
why the 65C02 may not run fast while the motor is on.

The other mode bits: bit 0 = latch mode, bit 1 = asynchronous mode (0 is synchronous), bit 2 = no
motor-off delay. [MAME]

**Motor off.** The drive stays enabled for about a second after `$C0E8`, unless mode bit 2 is set.
[HW] The delay is 2^23 clocks, 1.17 s. [MAME] Some programs go on reading the disk during that time.

**Reading.** The IWM shifts the bits from the disk into a register, first bit first. All disk bytes
start with a 1, so a byte is complete when that 1 reaches bit 7.

- In synchronous mode, the data register shows the bits as they come in. A program that reads it
  every 8 cycles gets for example `$07`, `$1E`, `$7B`, `$F6`: only the last one is a complete byte.
  The register keeps a complete byte until the second bit of the next one has come in. [HW]
- In asynchronous mode, the complete byte stays until it is read, then the register is cleared.
  [MAME]

**Writing,** in asynchronous mode: the program writes a byte to the data register, and the IWM takes
it when it has written the 8 bits of the one before. If there is no new byte by then, this is an
*underrun*: handshake bit 6 goes to 0, and the IWM stops writing. The IWM does the same with no
drive connected. [IWM][HW]

The access that sets Q7 and Q6 starts the write mode. The IWM takes the first byte 14 of its clocks
later, or 7 if mode bit 3 is set, and then one every 8 bits. [IWM] In the standard mode: [HW]

- With `STA $C0EF`, the store starts the write mode and also brings the byte. Without a second byte,
  the underrun shows 34 cycles after the store, sometimes 35.
- `STA $C08F,X` with X = `$60` reads `$C0EF` one cycle before the store. The read starts the write
  mode, and the byte still comes in time.
- With `BIT $C0EF` and then `STA $C0EF`, 4 cycles later, the byte is too late. This is no underrun:
  the IWM takes the byte 8 bits later, 34 cycles after the `BIT`. What it sends before that isn't
  known. In Snow it sends nothing.

**During a trap** the IWM goes on: the motor-off delay runs, and bytes are written. After a trap of
60 µs the handshake showed an underrun. [HW]

**The sense line** depends on the device. For a 5.25" drive it is 1 if the disk is write-protected,
and also while phase 1 is on. [MAME] For a SmartPort device it is the /ACK signal, see below.

### 11.2 The SmartPort bus

The UniDisk 3.5 isn't a simple drive. It has its own processor, and takes commands in packets. Apple
calls the protocol SmartPort. It uses the same wires of the disk connector, with other meanings.
"The Apple II" below is the program on the card's 65C02, with the IWM.

**The phase lines** have new meanings: [GSFW][DEV]

- Phases 1 and 3 both on: the bus is enabled, and a device listens to commands. A program that moves
  the head of a 5.25" drive never turns on these two opposite phases together, so both kinds of
  device can share the cable.
- While the bus is enabled, phase 0 is REQ, from the Apple II to the device.
- Phases 0 and 2 on, with 1 and 3 off: a bus reset. Every device forgets its ID. The firmware holds
  the phases this way for 80 ms.
- The device answers with /ACK, on the sense line.

The card's firmware switches the motor on for SmartPort, with drive 1 chosen. [SW] That would also
enable a 5.25" drive 1 at the end of the chain. So while phases 1 and 3 are on, the devices before
it don't pass the drive enable signal on. [GSFW]

**A command:** [GSFW][UD]

1. The Apple II waits for /ACK high, raises REQ, and sends a packet.
2. The device pulls /ACK low after the last byte. The Apple II drops REQ.
3. Commands with data for the device send another packet the same way, when /ACK is high again.
4. The device raises /ACK when its response is ready. The Apple II raises REQ, and the device sends.
5. The device pulls /ACK low after the last byte. The Apple II drops REQ, and the device releases
   /ACK.

The card's firmware polls 50 times for step 1 and 9 times for step 2, so a device has about 100
cycles to answer there. It waits for step 4 without a limit. [SW]

**A packet.** Every byte has bit 7 set, and takes 8 bits of 4 µs: [GSFW][ATN][UD]

| Bytes | Contents |
|---|---|
| `FF 3F CF F3 FC FF` | five sync patterns of 10 bits, `1111111100`. The UniDisk sends them twice, after one `FF`. |
| `C3` | start |
| 1 | destination: `$80` is the Apple II, `$81` and up are the devices along the chain |
| 1 | source |
| 1 | type: `$80` command, `$81` status, `$82` data |
| 1 | extended type: `$80` standard, `$C0` extended |
| 1 | status: an error code |
| 1 + 1 | the number of single bytes (length modulo 7), and of groups of 7 (length / 7) |
| | the single bytes, then the groups. Each starts with a byte of their top bits. Then come their low 7 bits. |
| 2 | checksum: the XOR of the seven header bytes and of the contents, sent as `sum \| $AA`, then `(sum >> 1) \| $AA` |
| `C8` | end |

A **command** has 9 bytes of contents: command number, parameter count, and the parameters without
the unit number. They are a buffer address, then a status code, control code or 3-byte block number.
READ and WRITE have a byte count there, and the block in the last three bytes. [GSFW][ATN]

**IDs.** After the bus reset the card sends INIT to ID 1, then 2, and so on. A device without an ID
takes the first one it sees, and connects the next device. A response status of 0 means that more
devices follow. The last device gives another status: the UniDisk `$40` [UD], other devices `$7F`
[DEV]. A device knows that it is the last one by a pin of its output connector, which smart devices
ground and a 5.25" drive leaves open. [BMOW][GSFW]

**Looking for a UniDisk.** Before it starts the Apple IIe, IIe Startup runs a small program on the
65C02 that resets the bus and sends an INIT. It counts the devices that answer. With nothing
connected, the program gives up waiting for /ACK after some time. But it waits without a limit for
the IWM's handshake bits, "ready" and "no underrun". These must therefore work with nothing
connected, or the program never ends. [SW]

### 11.3 The UniDisk 3.5

This section says what Snow's model of the drive does. It follows what the drive's firmware answers.

- All responses have the packet type "status", also for block data. [UD]
- **Parameter counts** are checked: STATUS 3, READBLOCK 3, WRITEBLOCK 3, FORMAT 1, CONTROL 3, INIT
  2, OPEN 1, CLOSE 1, READ 4, WRITE 4. With another count, the drive returns error `$04`, after it
  has received the data packet if the command has one. OPEN, CLOSE and command numbers above 9
  return error `$01`. [UD][GSFW]
- **STATUS** code 0 returns 4 bytes: the status `$E8` without a disk, `$F8` with one, `$FC` with a
  write-protected one, then the number of blocks, 1600, or 800 for a single-sided disk. Code 3
  returns the device information block, 25 bytes: the name `DISK 3.5`, type `$01`, subtype `$00`,
  version `$1000`. Code 5 returns 8 bytes about the last error. Other codes return error `$21`.
  [UD][ATN][GSFW]
- **READBLOCK, WRITEBLOCK** move 512 bytes. Errors: `$2F` no disk, `$2B` write-protected, `$2D` no
  such block, `$27` no sector found, as on a disk that isn't formatted. [UD]
- **READ, WRITE** move Macintosh blocks of 524 bytes, the 12 tag bytes first. Snow's images have no
  tags: they read as 0. [ATN]
- **FORMAT** formats both sides of the disk: any disk becomes an 800K one [UD], of zeros.
- **CONTROL** 0 resets, 4 ejects. 5, 6 and 7 load and run code in the drive's own memory: Snow
  returns error `$21` for them, as for any other code.
- **INIT**: a drive without an ID takes the one in the packet and returns status `$40`. A drive that
  already has an ID returns 0.

Images have 400 or 800 KB of 512-byte blocks in ProDOS order, with or without a 2IMG header. What
the Apple IIe writes stays in memory.

For 5.25" drives, Snow takes 16-sector images in DOS or ProDOS order, with or without a 2IMG header,
and WOZ images. A WOZ image has its own tracks, and the length of a bit on the disk comes from its
bit timing. Not modelled: FLUX tracks, and the random bits a real drive reads where a disk has no
flux changes. [WOZ]

### 11.4 The game port

- The connector has the Apple IIc's signals: paddles 0 and 1, buttons 0 and 1. [INF]
- A paddle is a resistor of 0 to 150 kΩ that sets the length of a timer of the NE558, the same chip
  as in the Apple IIe. [BOARD][TRM] `$C070` starts all four timers. Bit 7 of `$C064` to `$C067` is 1
  while one runs, about 2.8 ms at most. Without a paddle, a timer never ends. [TRM][TN][HW]
- A timer that runs isn't started again. [TN]
- With nothing connected, bit 7 of `$C060` and of `$C063`-`$C067` is 1, and 0 for the two buttons
  `$C061` and `$C062`. [HW]
- The IIGS slows its 65C816 down while a program reads the paddles in fast mode. Whether the card
  does that isn't known. [OPEN]

## 12. Virtual slots

IIe Startup loads firmware for seven slots. The user can move the cards in the Option Panel. This is
the usual setup: [SW][MG]

| Slot | Card | Its I/O |
|---|---|---|
| 1 | serial port (printer or modem) | trapped |
| 2 | AppleClock | trapped |
| 3 | 80-column display: the internal firmware | none |
| 4 | mouse | no I/O address seen in use [MG]. How it reaches the Mac isn't known. [OPEN] |
| 5 | SmartPort: ProDOS volumes on the Mac, and the UniDisk 3.5 | trapped, and the IWM |
| 6 | Disk II | the IWM |
| 7 | memory expansion card | trapped |

- The firmware of a slot first reads or writes `$CFFF`. The code then runs in its own page at
  `$Cn00`, which chooses its 2 KB at `$C800`. Apple asks this of every card.
- The memory expansion card can have up to 1 MB. That memory is the Mac's: IIe Startup keeps it in
  its own application memory. [TIL] A program on the Apple IIe writes an address to three registers
  of the card, then reads or writes bytes at a fourth. Each access traps, so the 65C02 stops for
  every byte. The 256 KB of the Apple IIe Card aren't used for it. Its firmware uses instructions
  such as `DEC` on these registers, so the order of the traps matters, see
  [8.4](#84-one-instruction-several-traps). [SW]
- The firmware asks the Mac for the **startup slot** each time the Apple IIe starts, with host call
  `$02`.
- AppleTalk is a virtual Workstation Card, which shares the Mac's node address. [MG]

## 13. The display

The Mac draws the Apple IIe's screen with QuickDraw, over the whole screen. Text has 40 or 80
columns of 24 lines. Graphics are lo-res, 40 × 48 in 16 colours, hi-res, 280 × 192 in 6 colours, and
their double versions. [TIL][WP]

**Choosing the traps.** IIe Startup keeps its own copy of `$08`, and updates it when a display
switch traps. At each change it works out which pages are shown, and writes `$21`: [SW]

| Mode | `$21` bits 7-2 |
|---|---|
| 40-column text or lo-res, page 1 | `$20` |
| 80-column text | `$28` |
| hi-res, page 1 | `$80` |
| hi-res with four lines of text | `$A0` |
| double hi-res | `$84` |
| double hi-res with 80-column text | `$AC` |

Once a program has switched from page 1 to page 2 or back, IIe Startup enables the traps of both
pages. Such a program draws on the hidden page before it shows it. All this leads to the rules of
Apple's technical note: stores to aux trap only in the 80-column and double modes, and stores to a
page that isn't shown don't trap. [TN][SW]

**Reset.** IIe Startup reads `$08` before it starts the 65C02, and takes it as the first display
mode. `$08` has to read 0 then: the firmware switches to text at the start, and IIe Startup only
redraws the screen if that changes the mode. [SW]

**The 560 × 384 mode.** On the LC and LC II, the pixel clock comes from the card: 17.2349 MHz, in
place of the Mac's 15.6672 MHz. One frame is 704 × 407 pixel clocks, 60.15 Hz. The LC III makes the
clock itself, 17.2340 MHz. [DN] On the LC and LC II, IIe Startup sets the mode with a bit in the V8
chip. On other Macs, it asks the video driver for it. [SW]

Both the 12" and the 13" monitor are supported. [TIL] How the picture is placed on the 13" one isn't
known. [OPEN]

## 14. Starting the card

What IIe Startup does, after its self-test: [SW]

1. Stop the 65C02: write `$0802` to `$20` as 16 bits, ack, and wait for a moment.
2. Through the Slinky, load the firmware, the slots' firmware and the vectors into upper main, and
   clear the rest of the memory. Fill the text page with spaces, except its screen holes.
3. Write `$80` to `$20`, and ack until the address in `$04` is `$FFFC`.
4. Write `$88` to `$20`, and ack. The 65C02 runs the Apple IIe's reset code.
5. From then on, poll `$01` and handle the traps. At each vertical blanking of the Mac, change `$0D`
   bit 6 and do the work of the virtual cards.

The reset code of the Apple IIe sets the display switches, reads `$C05C`, clears the keyboard, and
chooses between a cold and a warm start. A cold start shows the title and starts the disk of the
startup slot.

The card doesn't wait for the Mac between two traps. In the self-test, for example, the 65C02 takes
9 µs from the ack that starts it to its first trap. The Mac changes the tag in `$0D` in that time,
and expects the first trap's code to have the new tag. [SW]

## 15. The self-test of IIe Startup

IIe Startup tests the card each time it starts. The test is useful to check an emulator: each step
compares trap codes and data with the expected ones. If they differ, IIe Startup shows the problem
number of the step. [SW]

| Step | Test | Problem |
|---|---|---|
| 1 | All 256 KB of RAM, through the Slinky | 1 |
| 2 | Load a 65C02 program at `$2000`, and an NMI handler in D1 | |
| 3 | `$20` = `$80`, acks until `$FFFC`, `$20` = `$88` | 2 |
| 4 | With `$0D` = 3: a read and a write of `$C07D` give `$E1`, `$E0` | 7 |
| 5 | Eight stores to the display give `$0A $2A $0C $2C $02 $22 $04 $24` | 3 |
| 6 | A write and a read of `$C0E9` give `$38 $38` | 5 |
| 7 | With `$20` = `$98`, the stores give `$0B $2B $0D $2D $03 $23 $05 $25`. After each one the 65C02 writes `$C07D`. That trap shows after the read of `$04`, and the next ack releases it. | 6 |
| 8 | A write and a read of `$C0E8` give `$28 $28` | 4 |
| 9 | With `$21` = 0: a write and a read of `$C0A0` give `$08 $09` | 8 |
| 10 | `$18` = `$A0`: `$C000` and `$C010` read what they should, with `$0D` bit 7 set and clear | 9 |
| 11 | `$C019` follows `$0D` bit 6 | 10 |
| 12 | `$02 $00` runs the NMI handler, and `$20` bit 5 the IRQ handler | 11, 12 |
| 13 | With `$0D` bit 2 set, the 65C02 writes to the aux zero page. This goes to upper aux. After bit 2 is cleared, the 65C02 reads 0 at the same address, from aux. | 13 |
| 14 | The 65C02 can change the firmware at `$E000` with `$0D` bit 4 set, and can't with it clear | 14 |
| 15 | Eight display switches on, eight off: `$08` = `$FF`, then `$00` | 15 |
| 16 | The 65C02 tests a second zero page, the firmware banks, the language card and the IWM, and writes the result to `$C07D` | none |

**The result of step 16 isn't used.** The Mac reads it and ignores it. This matters, because a real
card fails there: the program expects `$C02B` bit 4 to show a second zero page, and a write to
`$C028` with bit 7 set to change the byte at `$FFFA`. On a real card, neither happens. [HW][SW]

## 16. What Apple II software notices

- There is no video circuit. Reads of unused I/O addresses return the last key code, where an Apple
  IIe returns the byte being displayed. Programs that find the position of the beam this way fail.
  [MG]
- The screen doesn't change while the motor of a 5.25" drive is on. If a program leaves the motor
  on, the screen stands still. [MG]
- Programs that use `$C029` fail. It is a video register of the IIGS, and some programs write to it
  without checking the machine. On this card, the write chooses the alternate firmware, and the
  program crashes at its next call of a ROM routine. [MG]
- Colours of double lo-res are wrong in every second column. [MG]
- Control-Open-Apple-Reset restarts the Apple IIe, and the Mac when the user quits. [MG]
- An access to I/O address `$xD` of the AppleTalk card's slot crashes the card and IIe Startup. [MG]

IIe Startup can freeze or crash when the A/ROSE extension is installed on the Mac, even without a
card that uses it. Apple's advice is to remove the extension. [TIL 11362]

## 17. What isn't known

- What `$C02B` bits 7-4 are for, `$0D` bit 5, and `$21` bit 0. No effect was found.
- The exact end of the part of the alternate firmware that shows during an NMI.
- Whether the paddle timers go on while the 65C02 is stopped in a trap. In Snow they don't.
- Why the 65C02 didn't stop any more in one test of single steps. After a reset during a recorded
  store and a start with `$20` = `$80`, the reset sequence came as it should. Then `$01` showed the
  first cycle of the program twice, and no other stop. In other tests the single steps went on as
  described in [7.2](#72-stopping-and-stepping).
- How late the first byte of an asynchronous write may come: 1 cycle after the start of the write
  mode is in time, 4 cycles are too late.
- Host calls `$05` and `$07`.
- How the mouse in slot 4 reaches the Mac.
- The register access times on Macs other than the LC III.
- The game port with a joystick in fast mode.
- The UniDisk's time to answer, its behaviour when a disk is changed, and the code that programs
  load into it.
- The size and place of the picture on a 13" monitor.
- The LC, the Color Classic and the LC 500 series weren't tested.

## Sources

- [DN] Apple, *Macintosh LC*, *Macintosh LC II* and *Macintosh LC III Developer Notes*.
- [IWM] Apple, *IWM Specification*, rev. 19, 1982.
- [TIL] Apple Tech Info Library 6571, *Apple IIe Card: Hardware Specifications*, 1993, and the
  *Apple IIe Card* data sheet, 1991.
- [TIL 11362] Apple Tech Info Library 11362, *Apple IIe Card: A/ROSE Causing Error Running IIe
  Startup*, 1995.
- [TRM] Apple, *Apple IIe Technical Reference Manual*.
- [TN], [ATN] [Apple II Technical
  Notes](https://downloads.reactivemicro.com/Apple%20II%20Items/Documentation/Manuals/Apple%20II%20Technical%20Notes/Apple%20II%20Technical%20Notes%20Index.htm).
- [GSFW] Apple, [*Apple IIGS Firmware
  Reference*](https://brutaldeluxe.fr/documentation/cortland/v2_01_AppleIIGSFirmwareReferenceManual.pdf),
  chapter 7.
- [MG] M.G., [*Apple //e Card notes*](http://apple2.guidero.us/doku.php/mg_notes/iie_card/start).
- [BOARD] [Photo of an Apple IIe Card](https://commons.wikimedia.org/wiki/File:Apple_IIe_Card.jpg),
  board 820-0444-A.
- [UD] Eric Smith, [UniDisk 3.5 firmware](https://git.applefritter.com/Apple-2-SW/a2-liron).
- [DEV] [FujiNet firmware](https://github.com/FujiNetWIFI/fujinet-firmware), `lib/bus/iwm`;
  [SmartportSD](https://gitlab.com/nyankat/smartportsd).
- [BMOW] Big Mess o' Wires, [SmartPort daisy chaining](https://www.bigmessowires.com/?p=4941).
- [WOZ] Applesauce, [*WOZ 2.1 Disk Image Reference*](https://applesaucefdc.com/woz/reference2/).
- [WP] Wikipedia, [*Apple IIe Card*](https://en.wikipedia.org/wiki/Apple_IIe_Card) and [*Mega
  II*](https://en.wikipedia.org/wiki/Mega_II).
- [MAME] [MAME](https://github.com/mamedev/mame): `src/devices/machine/iwm.cpp` and
  `src/devices/imagedev/floppy.cpp`.
