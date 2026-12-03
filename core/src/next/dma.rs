//! The DMA engine (MB610313): CSRs and pointer registers. The transfers are made by the bus,
//! which has the memory.

use serde::{Deserialize, Serialize};

pub const CSR_BUSEXC: u32 = 0x1000_0000;
pub const CSR_COMPLETE: u32 = 0x0800_0000;
pub const CSR_READ: u32 = 0x0400_0000;
pub const CSR_SUPDATE: u32 = 0x0200_0000;
pub const CSR_ENABLE: u32 = 0x0100_0000;

const CMD_SETENABLE: u32 = 0x0001_0000;
const CMD_SETSUPDATE: u32 = 0x0002_0000;
const CMD_SETREAD: u32 = 0x0004_0000;
const CMD_CLRCOMPLETE: u32 = 0x0008_0000;
const CMD_RESET: u32 = 0x0010_0000;
const CMD_INITBUF: u32 = 0x0020_0000;

/// Channels, by base / 0x10
pub const CH_SCSI: usize = 0x01;
pub const CH_SOUNDOUT: usize = 0x04;
pub const CH_ENETTX: usize = 0x11;
pub const CH_ENETRX: usize = 0x15;
pub const CH_VIDEO: usize = 0x18;
pub const CH_R2M: usize = 0x1C;
pub const CH_M2R: usize = 0x1D;

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Channel {
    pub csr: u32,
    /// Line buffer
    pub buf: [u8; 16],
    /// Fill position (dev->mem) or read position (mem->dev) in the buffer
    pub pos: usize,
    /// End of valid bytes in the buffer (mem->dev)
    pub end: usize,
    pub buffered: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Dma {
    pub ch: Vec<Channel>,
    /// Pointer slots 0x02004000-0x020041FF
    pub ptr: Vec<u32>,
}

impl Default for Dma {
    fn default() -> Self {
        Self {
            ch: vec![Channel::default(); 32],
            ptr: vec![0; 0x80],
        }
    }
}

impl Dma {
    pub fn next(&self, c: usize) -> u32 {
        self.ptr[c * 4]
    }
    pub fn set_next(&mut self, c: usize, v: u32) {
        self.ptr[c * 4] = v;
    }
    pub fn limit(&self, c: usize) -> u32 {
        self.ptr[c * 4 + 1]
    }
    pub fn enabled(&self, c: usize) -> bool {
        self.ch[c].csr & CSR_ENABLE != 0
    }
    pub fn dev_to_mem(&self, c: usize) -> bool {
        self.ch[c].csr & CSR_READ != 0
    }

    /// Whether a mem->dev channel, stopped at the end of its buffer, still holds bytes of the
    /// last line for the device
    pub fn holds_bytes_for_device(&self, c: usize) -> bool {
        let ch = &self.ch[c];
        ch.csr & (CSR_READ | CSR_COMPLETE) == CSR_COMPLETE && ch.pos < ch.end
    }

    pub fn write_csr(&mut self, c: usize, val: u32) {
        let ch = &mut self.ch[c];
        ch.csr = (ch.csr & !CSR_READ) | if val & CMD_SETREAD != 0 { CSR_READ } else { 0 };
        if val & CMD_RESET != 0 {
            ch.csr &= !(CSR_ENABLE | CSR_SUPDATE | CSR_COMPLETE | CSR_BUSEXC);
        }
        if val & CMD_INITBUF != 0 {
            ch.buffered = false;
            ch.pos = 0;
            ch.end = 0;
        }
        if val & CMD_SETSUPDATE != 0 {
            ch.csr |= CSR_SUPDATE;
        }
        if val & CMD_SETENABLE != 0 {
            ch.csr |= CSR_ENABLE;
        }
        if val & CMD_CLRCOMPLETE != 0 && ch.csr & CSR_ENABLE != 0 {
            ch.csr &= !CSR_COMPLETE;
        }
        // The video channel's interrupt goes away with any write that leaves it not complete
        if c == CH_VIDEO && val & CMD_RESET != 0 {
            ch.csr &= !CSR_COMPLETE;
        }
    }

    /// Write of a pointer slot; `init` for the +0x200 alias
    pub fn write_ptr(&mut self, idx: usize, val: u32, init: bool) {
        self.ptr[idx] = val;
        if init && idx.is_multiple_of(4) {
            let ch = &mut self.ch[idx / 4];
            ch.buffered = false;
            ch.pos = (val & 15) as usize;
            ch.end = 0;
        }
    }

    /// The current buffer ended: chain or stop
    pub fn buffer_end(&mut self, c: usize, start_of_buffer: u32) {
        let reached = self.next(c);
        if c >= 1 && c != 0x05 && c != 0x09 && c != 0x0D && c != CH_M2R {
            self.ptr[c * 4 - 3] = reached;
            self.ptr[c * 4 - 4] = start_of_buffer;
        }
        let ch = &mut self.ch[c];
        if ch.csr & CSR_SUPDATE != 0 {
            self.ptr[c * 4] = self.ptr[c * 4 + 2];
            self.ptr[c * 4 + 1] = self.ptr[c * 4 + 3];
            self.ch[c].csr &= !CSR_SUPDATE;
            self.ch[c].csr |= CSR_COMPLETE;
        } else {
            ch.csr &= !CSR_ENABLE;
            ch.csr |= CSR_COMPLETE;
        }
    }

    pub fn irq(&self, c: usize) -> bool {
        self.ch[c].csr & CSR_COMPLETE != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_stopped_at_the_end_of_its_buffer_holds_the_last_line() {
        let mut dma = Dma::default();
        dma.write_csr(CH_SCSI, CMD_SETENABLE);
        dma.ch[CH_SCSI].end = 16;
        dma.buffer_end(CH_SCSI, 0);
        assert!(!dma.enabled(CH_SCSI));
        assert!(dma.holds_bytes_for_device(CH_SCSI));
        dma.ch[CH_SCSI].pos = 16;
        assert!(!dma.holds_bytes_for_device(CH_SCSI));
        // The guest drops them with a reset
        dma.ch[CH_SCSI].pos = 1;
        dma.write_csr(CH_SCSI, CMD_RESET);
        assert!(!dma.holds_bytes_for_device(CH_SCSI));
    }
}
