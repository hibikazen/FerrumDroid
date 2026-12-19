use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use super::{VirtQueue, VirtioBackend, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

pub const VIRTIO_BLK_ID: u32 = 2;
pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;

pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// VirtIO Block device backed by a host disk image file (e.g. Android `.img`).
pub struct VirtioBlk {
    file: File,
    capacity_sectors: u64,
}

impl VirtioBlk {
    pub fn new(file: File) -> std::io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            capacity_sectors: len / 512,
        })
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    /// Processes all available descriptor chains in queue 0 against guest RAM.
    pub fn process_queue(&mut self, queue: &mut VirtQueue, ram: &mut [u8]) -> usize {
        let mut processed = 0;
        while let Some(head) = queue.pop_avail(ram) {
            let written = self.handle_request(queue, ram, head);
            queue.push_used(ram, head, written);
            processed += 1;
        }
        processed
    }

    fn handle_request(&mut self, queue: &VirtQueue, ram: &mut [u8], head: u16) -> u32 {
        let Some(hdr_desc) = queue.read_desc(ram, head) else {
            return 0;
        };
        if hdr_desc.len < 16 || (hdr_desc.addr as usize) + 16 > ram.len() {
            return 0;
        }
        let h = hdr_desc.addr as usize;
        let req_type = u32::from_le_bytes(ram[h..h + 4].try_into().unwrap());
        let sector = u64::from_le_bytes(ram[h + 8..h + 16].try_into().unwrap());

        let mut cur = hdr_desc;
        let mut data_descs = Vec::new();
        while (cur.flags & VRING_DESC_F_NEXT) != 0 {
            let Some(next) = queue.read_desc(ram, cur.next) else {
                return 0;
            };
            data_descs.push(next);
            cur = next;
        }
        let Some(status_desc) = data_descs.pop() else {
            return 0;
        };

        let mut total_written = 0u32;
        let mut status = VIRTIO_BLK_S_OK;
        let mut byte_offset = sector.saturating_mul(512);

        for d in data_descs {
            let addr = d.addr as usize;
            let len = d.len as usize;
            if addr.saturating_add(len) > ram.len() {
                status = VIRTIO_BLK_S_IOERR;
                break;
            }
            match req_type {
                VIRTIO_BLK_T_IN if (d.flags & VRING_DESC_F_WRITE) != 0 => {
                    if self.file.seek(SeekFrom::Start(byte_offset)).is_err()
                        || self.file.read_exact(&mut ram[addr..addr + len]).is_err()
                    {
                        status = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                    total_written += d.len;
                }
                VIRTIO_BLK_T_OUT if (d.flags & VRING_DESC_F_WRITE) == 0 => {
                    if self.file.seek(SeekFrom::Start(byte_offset)).is_err()
                        || self.file.write_all(&ram[addr..addr + len]).is_err()
                    {
                        status = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                }
                VIRTIO_BLK_T_GET_ID if (d.flags & VRING_DESC_F_WRITE) != 0 => {
                    let id = b"ferrumdroid-blk\0";
                    let n = len.min(id.len());
                    ram[addr..addr + n].copy_from_slice(&id[..n]);
                    total_written += n as u32;
                }
                _ => {
                    status = VIRTIO_BLK_S_UNSUPP;
                    break;
                }
            }
            byte_offset = byte_offset.saturating_add(len as u64);
        }

        if (status_desc.addr as usize) < ram.len() {
            ram[status_desc.addr as usize] = status;
            total_written += 1;
        }
        total_written
    }
}

impl VirtioBackend for VirtioBlk {
    fn device_id(&self) -> u32 {
        VIRTIO_BLK_ID
    }

    fn features(&self) -> u64 {
        1u64 << 32 // VIRTIO_F_VERSION_1
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let cap_bytes = self.capacity_sectors.to_le_bytes();
        for (i, b) in data.iter_mut().enumerate() {
            let idx = offset as usize + i;
            *b = if idx < cap_bytes.len() {
                cap_bytes[idx]
            } else {
                0
            };
        }
    }

    fn num_queues(&self) -> usize {
        1
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue], ram: &mut [u8]) -> bool {
        if queue_idx == 0 {
            if let Some(q) = queues.get_mut(0) {
                return self.process_queue(q, ram) > 0;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::MmioDevice;
    use crate::virtio::{VirtioMmio, VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION};

    #[test]
    fn virtio_blk_reads_and_writes_sectors() {
        let tmp = std::env::temp_dir().join("ferrumdroid_blk_test.img");
        {
            let mut f = File::create(&tmp).unwrap();
            let mut sector0 = vec![0u8; 512];
            sector0[..11].copy_from_slice(b"FERRUMDROID");
            f.write_all(&sector0).unwrap();
            f.write_all(&vec![0u8; 512]).unwrap();
        }

        let file = File::options().read(true).write(true).open(&tmp).unwrap();
        let blk = VirtioBlk::new(file).unwrap();
        assert_eq!(blk.capacity_sectors(), 2);

        let mut mmio = VirtioMmio::new(blk);
        let mut buf = [0u8; 4];
        mmio.read(0x000, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), VIRTIO_MMIO_MAGIC);
        mmio.read(0x004, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), VIRTIO_MMIO_VERSION);
        mmio.read(0x008, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), VIRTIO_BLK_ID);

        // Set up virtqueue 0 in a 64 KiB guest RAM buffer
        let mut ram = vec![0u8; 65536];
        let desc_addr = 0x1000u64;
        let avail_addr = 0x2000u64;
        let used_addr = 0x3000u64;
        let hdr_addr = 0x4000u64;
        let data_addr = 0x5000u64;
        let status_addr = 0x6000u64;

        mmio.write(0x030, &0u32.to_le_bytes()); // QueueSel = 0
        mmio.write(0x038, &8u32.to_le_bytes()); // QueueNum = 8
        mmio.write(0x080, &(desc_addr as u32).to_le_bytes());
        mmio.write(0x090, &(avail_addr as u32).to_le_bytes());
        mmio.write(0x0A0, &(used_addr as u32).to_le_bytes());
        mmio.write(0x044, &1u32.to_le_bytes()); // QueueReady = 1

        // Request header: VIRTIO_BLK_T_IN (0), sector 0
        ram[hdr_addr as usize..hdr_addr as usize + 4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());

        // Desc 0: header -> next 1
        write_desc(&mut ram, desc_addr as usize, 0, hdr_addr, 16, VRING_DESC_F_NEXT, 1);
        // Desc 1: data (writeable by device) -> next 2
        write_desc(
            &mut ram,
            desc_addr as usize,
            1,
            data_addr,
            512,
            VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
            2,
        );
        // Desc 2: status byte (writeable by device)
        write_desc(
            &mut ram,
            desc_addr as usize,
            2,
            status_addr,
            1,
            VRING_DESC_F_WRITE,
            0,
        );

        // Avail ring: idx = 1, ring[0] = 0
        ram[avail_addr as usize + 2..avail_addr as usize + 4].copy_from_slice(&1u16.to_le_bytes());
        ram[avail_addr as usize + 4..avail_addr as usize + 6].copy_from_slice(&0u16.to_le_bytes());

        let processed = {
            let mut q_clone = mmio.queues_mut()[0].clone();
            let count = mmio.backend_mut().process_queue(&mut q_clone, &mut ram);
            mmio.queues_mut()[0] = q_clone;
            count
        };

        assert_eq!(processed, 1);
        assert_eq!(ram[status_addr as usize], VIRTIO_BLK_S_OK);
        assert_eq!(&ram[data_addr as usize..data_addr as usize + 11], b"FERRUMDROID");
        let _ = std::fs::remove_file(tmp);
    }

    fn write_desc(
        ram: &mut [u8],
        base: usize,
        idx: usize,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let off = base + idx * 16;
        ram[off..off + 8].copy_from_slice(&addr.to_le_bytes());
        ram[off + 8..off + 12].copy_from_slice(&len.to_le_bytes());
        ram[off + 12..off + 14].copy_from_slice(&flags.to_le_bytes());
        ram[off + 14..off + 16].copy_from_slice(&next.to_le_bytes());
    }
}
