use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{VirtQueue, VirtioBackend, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};
use crate::virgl_ffi::{VirglBox, VirglIovec, VirglRenderer, VirglRendererResourceCreateArgs};

pub const VIRTIO_GPU_ID: u32 = 16;
pub const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;

pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
pub const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;
pub const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
pub const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
pub const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
pub const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
pub const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
pub const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0207;

pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
pub const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;

#[derive(Debug, Clone)]
pub struct SharedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>, // 0x00RRGGBB for softbuffer
}

struct Resource2d {
    width: u32,
    height: u32,
    pixels: Vec<u8>, // BGRA8 / RGBA8 raw 4-bpp
    backing: Vec<(u64, u32)>,
}

struct Resource3d {
    width: u32,
    height: u32,
    backing: Vec<(u64, u32)>,
}

/// VirtIO-GPU 2D/3D device that renders guest scanouts into a shared `SharedFrame`.
pub struct VirtioGpu {
    width: u32,
    height: u32,
    resources: HashMap<u32, Resource2d>,
    resources_3d: HashMap<u32, Resource3d>,
    scanout_resource: u32,
    frame_out: Arc<Mutex<Option<SharedFrame>>>,
    virgl: Option<VirglRenderer>,
    last_scanout_poll: Instant,
}

impl VirtioGpu {
    pub fn new(width: u32, height: u32, frame_out: Arc<Mutex<Option<SharedFrame>>>) -> Self {
        Self {
            width,
            height,
            resources: HashMap::new(),
            resources_3d: HashMap::new(),
            scanout_resource: 0,
            frame_out,
            virgl: None,
            last_scanout_poll: Instant::now(),
        }
    }

    fn publish_bgra_frame(&self, width: u32, height: u32, bgra: &[u8]) {
        let mut out = Vec::with_capacity((width * height) as usize);
        for chunk in bgra.chunks_exact(4) {
            let px = ((chunk[2] as u32) << 16)
                | ((chunk[1] as u32) << 8)
                | (chunk[0] as u32);
            out.push(px);
        }
        if let Ok(mut guard) = self.frame_out.lock() {
            *guard = Some(SharedFrame {
                width,
                height,
                pixels: out,
            });
        }
    }

    pub fn attach_virgl(&mut self, virgl: VirglRenderer) {
        self.virgl = Some(virgl);
    }

    pub fn process_control_queue(&mut self, queue: &mut VirtQueue, ram: &mut [u8]) -> usize {
        let mut count = 0;
        while let Some(head) = queue.pop_avail(ram) {
            let written = self.handle_cmd(queue, ram, head);
            queue.push_used(ram, head, written);
            count += 1;
        }
        count
    }

    fn handle_cmd(&mut self, queue: &VirtQueue, ram: &mut [u8], head: u16) -> u32 {
        let mut req_chain: Vec<(u64, u32)> = Vec::new();
        let mut resp_desc = None;
        let mut cur = Some(head);
        let mut hops = 0usize;
        while let Some(idx) = cur {
            if hops > queue.size as usize {
                break;
            }
            hops += 1;
            let Some(d) = queue.read_desc(ram, idx) else {
                break;
            };
            if (d.flags & VRING_DESC_F_WRITE) != 0 {
                if resp_desc.is_none() {
                    resp_desc = Some(d);
                }
            } else {
                req_chain.push((d.addr, d.len));
            }
            cur = if (d.flags & VRING_DESC_F_NEXT) != 0 {
                Some(d.next)
            } else {
                None
            };
        }
        let Some(&(req_addr_u64, req_len_u32)) = req_chain.first() else {
            return 0;
        };
        if req_len_u32 < 24 || (req_addr_u64 as usize) + (req_len_u32 as usize) > ram.len() {
            return 0;
        }
        let req_addr = req_addr_u64 as usize;
        let req_len = req_len_u32 as usize;
        let cmd_type = u32::from_le_bytes(ram[req_addr..req_addr + 4].try_into().unwrap());

        if let Some(v) = &self.virgl {
            v.ensure_current();
        }
        let mut resp_type = VIRTIO_GPU_RESP_OK_NODATA;
        let mut resp_len = 24u32;

        match cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                resp_type = VIRTIO_GPU_RESP_OK_DISPLAY_INFO;
                if let Some(rd) = resp_desc {
                    if (rd.flags & VRING_DESC_F_WRITE) != 0
                        && rd.len >= 48
                        && (rd.addr as usize) + 48 <= ram.len()
                    {
                        let r = rd.addr as usize;
                        ram[r..r + 48].fill(0);
                        // pmodes[0].r: x=0, y=0, width, height, enabled=1
                        ram[r + 32..r + 36].copy_from_slice(&self.width.to_le_bytes());
                        ram[r + 36..r + 40].copy_from_slice(&self.height.to_le_bytes());
                        ram[r + 40..r + 44].copy_from_slice(&1u32.to_le_bytes());
                        resp_len = 48;
                    }
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D if req_len >= 40 => {
                let res_id = read_u32(ram, req_addr + 24);
                let w = read_u32(ram, req_addr + 32);
                let h = read_u32(ram, req_addr + 36);
                let byte_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                self.resources.insert(
                    res_id,
                    Resource2d {
                        width: w,
                        height: h,
                        pixels: vec![0; byte_len],
                        backing: Vec::new(),
                    },
                );
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF if req_len >= 28 => {
                let res_id = read_u32(ram, req_addr + 24);
                self.resources.remove(&res_id);
                self.resources_3d.remove(&res_id);
                if let Some(v) = &self.virgl {
                    v.resource_unref(res_id);
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING if req_len >= 32 => {
                let res_id = read_u32(ram, req_addr + 24);
                let nr_entries = read_u32(ram, req_addr + 28) as usize;
                let mut entries = Vec::with_capacity(nr_entries);
                if req_len >= 32 + nr_entries * 16 {
                    for i in 0..nr_entries {
                        let off = req_addr + 32 + i * 16;
                        let addr = u64::from_le_bytes(ram[off..off + 8].try_into().unwrap());
                        let len = read_u32(ram, off + 8);
                        entries.push((addr, len));
                    }
                } else if let Some(&(ent_addr, ent_len)) = req_chain.get(1) {
                    let ea = ent_addr as usize;
                    let el = ent_len as usize;
                    if ea.saturating_add(el) <= ram.len() {
                        for i in 0..nr_entries.min(el / 16) {
                            let off = ea + i * 16;
                            let addr = u64::from_le_bytes(ram[off..off + 8].try_into().unwrap());
                            let len = read_u32(ram, off + 8);
                            entries.push((addr, len));
                        }
                    }
                }
                if let Some(v) = &self.virgl {
                    let mut iovs: Vec<VirglIovec> = entries
                        .iter()
                        .filter_map(|&(addr, len)| {
                            let a = addr as usize;
                            let l = len as usize;
                            if a.saturating_add(l) <= ram.len() {
                                Some(VirglIovec {
                                    iov_base: ram[a..].as_mut_ptr() as *mut std::ffi::c_void,
                                    iov_len: l,
                                })
                            } else {
                                None
                            }
                        })
                        .collect();
                    v.resource_attach_iov(res_id as i32, &mut iovs);
                }
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing = entries;
                } else if let Some(res3) = self.resources_3d.get_mut(&res_id) {
                    res3.backing = entries;
                } else if self.virgl.is_none() {
                    resp_type = VIRTIO_GPU_RESP_ERR_UNSPEC;
                }
            }
            VIRTIO_GPU_CMD_SET_SCANOUT if req_len >= 48 => {
                let res_id = read_u32(ram, req_addr + 44);
                eprintln!("[virtio-gpu] SET_SCANOUT res_id={res_id}");
                self.scanout_resource = res_id;
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D if req_len >= 56 => {
                let res_id = read_u32(ram, req_addr + 48);
                if let Some(res) = self.resources.get_mut(&res_id) {
                    // Copy linear backing pages into resource pixel buffer
                    let mut dst_off = 0usize;
                    for &(b_addr, b_len) in &res.backing {
                        let src = b_addr as usize;
                        let len = (b_len as usize).min(res.pixels.len().saturating_sub(dst_off));
                        if src.saturating_add(len) <= ram.len() {
                            res.pixels[dst_off..dst_off + len].copy_from_slice(&ram[src..src + len]);
                            dst_off += len;
                        }
                    }
                } else {
                    resp_type = VIRTIO_GPU_RESP_ERR_UNSPEC;
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH if req_len >= 44 => {
                let res_id = read_u32(ram, req_addr + 40);
                if res_id == self.scanout_resource {
                    if let Some(res) = self.resources.get(&res_id) {
                        self.publish_bgra_frame(res.width, res.height, &res.pixels);
                    } else if let Some(res3) = self.resources_3d.get(&res_id) {
                        if let Some(v) = &self.virgl {
                            let w = res3.width;
                            let h = res3.height;
                            let mut buf = vec![0u8; (w as usize).saturating_mul(h as usize).saturating_mul(4)];
                            if !buf.is_empty() {
                                let mut iov = [VirglIovec {
                                    iov_base: buf.as_mut_ptr() as *mut std::ffi::c_void,
                                    iov_len: buf.len(),
                                }];
                                v.transfer_read_iov(
                                    res_id,
                                    0,
                                    0,
                                    w * 4,
                                    0,
                                    VirglBox { x: 0, y: 0, z: 0, w, h, d: 1 },
                                    0,
                                    &mut iov,
                                );
                                self.publish_bgra_frame(w, h, &buf);
                            }
                        }
                    }
                }
            }
            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                resp_type = VIRTIO_GPU_RESP_OK_CAPSET_INFO;
                if let Some(rd) = resp_desc {
                    if (rd.flags & VRING_DESC_F_WRITE) != 0
                        && rd.len >= 40
                        && (rd.addr as usize) + 40 <= ram.len()
                    {
                        let (max_ver, max_size) = self
                            .virgl
                            .as_ref()
                            .map(|v| v.get_cap_set(1))
                            .unwrap_or((1, 512));
                        let r = rd.addr as usize;
                        ram[r..r + 40].fill(0);
                        ram[r + 24..r + 28].copy_from_slice(&1u32.to_le_bytes()); // capset_id = VIRGL
                        ram[r + 28..r + 32].copy_from_slice(&max_ver.to_le_bytes());
                        ram[r + 32..r + 36].copy_from_slice(&max_size.to_le_bytes());
                        resp_len = 40;
                    }
                }
            }
            VIRTIO_GPU_CMD_GET_CAPSET if req_len >= 32 => {
                let capset_id = read_u32(ram, req_addr + 24);
                let capset_ver = read_u32(ram, req_addr + 28);
                resp_type = VIRTIO_GPU_RESP_OK_CAPSET;
                if let Some(rd) = resp_desc {
                    if (rd.flags & VRING_DESC_F_WRITE) != 0
                        && rd.len >= 32
                        && (rd.addr as usize) + (rd.len as usize) <= ram.len()
                    {
                        let cap_len = (rd.len as usize) - 24;
                        let r = rd.addr as usize;
                        ram[r..r + (rd.len as usize)].fill(0);
                        if let Some(v) = &self.virgl {
                            let (_, max_sz) = v.get_cap_set(capset_id);
                            let fill_len = (max_sz as usize).min(cap_len);
                            v.fill_caps(capset_id, capset_ver, &mut ram[r + 24..r + 24 + fill_len]);
                            resp_len = (24 + fill_len) as u32;
                        } else {
                            resp_len = 32;
                        }
                    }
                }
            }
            VIRTIO_GPU_CMD_CTX_CREATE => {
                let ctx_id = read_u32(ram, req_addr + 16); // hdr.ctx_id
                eprintln!("[virtio-gpu] CTX_CREATE ctx_id={ctx_id}");
                if let Some(v) = &self.virgl {
                    v.context_create(ctx_id, "ferrum-ctx");
                }
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            VIRTIO_GPU_CMD_CTX_DESTROY => {
                let ctx_id = read_u32(ram, req_addr + 16);
                if let Some(v) = &self.virgl {
                    v.context_destroy(ctx_id);
                }
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE if req_len >= 28 => {
                let ctx_id = read_u32(ram, req_addr + 16) as i32;
                let res_id = read_u32(ram, req_addr + 24) as i32;
                if let Some(v) = &self.virgl {
                    v.ctx_attach_resource(ctx_id, res_id);
                }
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE if req_len >= 28 => {
                let ctx_id = read_u32(ram, req_addr + 16) as i32;
                let res_id = read_u32(ram, req_addr + 24) as i32;
                if let Some(v) = &self.virgl {
                    v.ctx_detach_resource(ctx_id, res_id);
                }
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D if req_len >= 72 => {
                let res_id = read_u32(ram, req_addr + 24);
                let target = read_u32(ram, req_addr + 28);
                let format = read_u32(ram, req_addr + 32);
                let bind = read_u32(ram, req_addr + 36);
                let width = read_u32(ram, req_addr + 40);
                let height = read_u32(ram, req_addr + 44);
                let depth = read_u32(ram, req_addr + 48);
                let array_size = read_u32(ram, req_addr + 52);
                let last_level = read_u32(ram, req_addr + 56);
                let nr_samples = read_u32(ram, req_addr + 60);
                let flags = read_u32(ram, req_addr + 64);
                eprintln!("[virtio-gpu] RESOURCE_CREATE_3D res_id={res_id} {width}x{height} fmt={format} bind={bind}");
                if let Some(v) = &self.virgl {
                    v.resource_create(VirglRendererResourceCreateArgs {
                        handle: res_id,
                        target,
                        format,
                        bind,
                        width,
                        height,
                        depth,
                        array_size,
                        last_level,
                        nr_samples,
                        flags,
                    });
                }
                self.resources_3d.insert(
                    res_id,
                    Resource3d {
                        width,
                        height,
                        backing: Vec::new(),
                    },
                );
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D if req_len >= 72 => {
                let ctx_id = read_u32(ram, req_addr + 16);
                let bx = VirglBox {
                    x: read_u32(ram, req_addr + 24),
                    y: read_u32(ram, req_addr + 28),
                    z: read_u32(ram, req_addr + 32),
                    w: read_u32(ram, req_addr + 36),
                    h: read_u32(ram, req_addr + 40),
                    d: read_u32(ram, req_addr + 44),
                };
                let offset = u64::from_le_bytes(ram[req_addr + 48..req_addr + 56].try_into().unwrap());
                let res_id = read_u32(ram, req_addr + 56);
                let level = read_u32(ram, req_addr + 60) as i32;
                let stride = read_u32(ram, req_addr + 64);
                let layer_stride = read_u32(ram, req_addr + 68);
                if let Some(v) = &self.virgl {
                    let mut iovs = self
                        .resources_3d
                        .get(&res_id)
                        .map(|r| backing_to_iovs(&r.backing, ram))
                        .unwrap_or_default();
                    v.transfer_write_iov(res_id, ctx_id, level, stride, layer_stride, bx, offset, &mut iovs);
                }
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D if req_len >= 72 => {
                let ctx_id = read_u32(ram, req_addr + 16);
                let bx = VirglBox {
                    x: read_u32(ram, req_addr + 24),
                    y: read_u32(ram, req_addr + 28),
                    z: read_u32(ram, req_addr + 32),
                    w: read_u32(ram, req_addr + 36),
                    h: read_u32(ram, req_addr + 40),
                    d: read_u32(ram, req_addr + 44),
                };
                let offset = u64::from_le_bytes(ram[req_addr + 48..req_addr + 56].try_into().unwrap());
                let res_id = read_u32(ram, req_addr + 56);
                let level = read_u32(ram, req_addr + 60);
                let stride = read_u32(ram, req_addr + 64);
                let layer_stride = read_u32(ram, req_addr + 68);
                if let Some(v) = &self.virgl {
                    let mut iovs = self
                        .resources_3d
                        .get(&res_id)
                        .map(|r| backing_to_iovs(&r.backing, ram))
                        .unwrap_or_default();
                    v.transfer_read_iov(res_id, ctx_id, level, stride, layer_stride, bx, offset, &mut iovs);
                }
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            VIRTIO_GPU_CMD_SUBMIT_3D if req_len >= 32 => {
                let ctx_id = read_u32(ram, req_addr + 16) as i32;
                let size = read_u32(ram, req_addr + 24) as usize;
                let cmd_off = req_addr + 32;
                if let Some(v) = &self.virgl {
                    if cmd_off.saturating_add(size) <= req_addr + req_len {
                        v.submit_cmd(ctx_id, &mut ram[cmd_off..cmd_off + size]);
                        v.poll();
                    } else if let Some(&(c_addr, c_len)) = req_chain.get(1) {
                        let ca = c_addr as usize;
                        let cl = (c_len as usize).min(size);
                        if ca.saturating_add(cl) <= ram.len() {
                            v.submit_cmd(ctx_id, &mut ram[ca..ca + cl]);
                            v.poll();
                        }
                    }
                }
                resp_type = VIRTIO_GPU_RESP_OK_NODATA;
            }
            _ => {
                resp_type = VIRTIO_GPU_RESP_ERR_UNSPEC;
            }
        }

        let mut hdr_tail = [0u8; 20];
        hdr_tail.copy_from_slice(&ram[req_addr + 4..req_addr + 24]);

        if let Some(rd) = resp_desc {
            if (rd.flags & VRING_DESC_F_WRITE) != 0
                && rd.len >= 24
                && (rd.addr as usize) + 24 <= ram.len()
            {
                let r = rd.addr as usize;
                ram[r..r + 4].copy_from_slice(&resp_type.to_le_bytes());
                ram[r + 4..r + 24].copy_from_slice(&hdr_tail);
                return resp_len;
            }
        }
        0
    }
}

fn backing_to_iovs(backing: &[(u64, u32)], ram: &mut [u8]) -> Vec<VirglIovec> {
    backing
        .iter()
        .filter_map(|&(addr, len)| {
            let a = addr as usize;
            let l = len as usize;
            if a.saturating_add(l) <= ram.len() {
                Some(VirglIovec {
                    iov_base: ram[a..].as_mut_ptr() as *mut std::ffi::c_void,
                    iov_len: l,
                })
            } else {
                None
            }
        })
        .collect()
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

impl VirtioBackend for VirtioGpu {
    fn device_id(&self) -> u32 {
        VIRTIO_GPU_ID
    }

    fn features(&self) -> u64 {
        (1u64 << 32) | if self.virgl.is_some() { VIRTIO_GPU_F_VIRGL } else { 0 }
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        // virtio_gpu_config: events_read(4), events_clear(4), num_scanouts(4)=1, num_capsets(4)
        let mut cfg = [0u8; 16];
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
        let capsets: u32 = if self.virgl.is_some() { 1 } else { 0 };
        cfg[12..16].copy_from_slice(&capsets.to_le_bytes());
        for (i, b) in data.iter_mut().enumerate() {
            let idx = offset as usize + i;
            *b = if idx < cfg.len() { cfg[idx] } else { 0 };
        }
    }

    fn num_queues(&self) -> usize {
        2
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue], ram: &mut [u8]) -> bool {
        if queue_idx == 0 {
            if let Some(q) = queues.get_mut(0) {
                return self.process_control_queue(q, ram) > 0;
            }
        }
        false
    }

    fn poll(&mut self, _queues: &mut [VirtQueue], ram: &mut [u8]) -> bool {
        if self.scanout_resource == 0
            || self.last_scanout_poll.elapsed() < Duration::from_millis(33)
        {
            return false;
        }
        self.last_scanout_poll = Instant::now();
        let res_id = self.scanout_resource;
        if let Some(res) = self.resources.get_mut(&res_id) {
            if res.backing.is_empty() || res.pixels.is_empty() {
                return false;
            }
            let mut dst_off = 0usize;
            for &(b_addr, b_len) in &res.backing {
                let src = b_addr as usize;
                let len = (b_len as usize).min(res.pixels.len().saturating_sub(dst_off));
                if src.saturating_add(len) <= ram.len() {
                    res.pixels[dst_off..dst_off + len].copy_from_slice(&ram[src..src + len]);
                    dst_off += len;
                }
            }
            let w = res.width;
            let h = res.height;
            let pixels = std::mem::take(&mut res.pixels);
            self.publish_bgra_frame(w, h, &pixels);
            if let Some(res) = self.resources.get_mut(&res_id) {
                res.pixels = pixels;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_gpu_renders_scanout_frame() {
        let shared = Arc::new(Mutex::new(None));
        let mut gpu = VirtioGpu::new(4, 2, shared.clone());
        let mut q = VirtQueue::new(16);
        q.ready = true;
        q.size = 16;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;

        let mut ram = vec![0u8; 65536];
        let fb_addr = 0x8000usize;
        // 4x2 BGRA pixels: Red = (B=0, G=0, R=255, A=255)
        for px in ram[fb_addr..fb_addr + 32].chunks_exact_mut(4) {
            px.copy_from_slice(&[0x00, 0x00, 0xFF, 0xFF]);
        }

        // Helper to run 1 command
        let mut avail_idx = 0u16;
        let mut send = |cmd: &[u8]| {
            let req = 0x4000usize;
            let resp = 0x5000usize;
            ram[req..req + cmd.len()].copy_from_slice(cmd);
            write_desc(&mut ram, 0x1000, 0, req as u64, cmd.len() as u32, VRING_DESC_F_NEXT, 1);
            write_desc(&mut ram, 0x1000, 1, resp as u64, 48, VRING_DESC_F_WRITE, 0);
            let slot = (avail_idx as usize) % 16;
            ram[0x2004 + slot * 2..0x2004 + slot * 2 + 2].copy_from_slice(&0u16.to_le_bytes());
            avail_idx += 1;
            ram[0x2002..0x2004].copy_from_slice(&avail_idx.to_le_bytes());
            gpu.process_control_queue(&mut q, &mut ram);
            read_u32(&ram, resp)
        };

        // 1. RESOURCE_CREATE_2D (id=1, 4x2)
        let mut c1 = vec![0u8; 40];
        c1[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_CREATE_2D.to_le_bytes());
        c1[24..28].copy_from_slice(&1u32.to_le_bytes());
        c1[32..36].copy_from_slice(&4u32.to_le_bytes());
        c1[36..40].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(send(&c1), VIRTIO_GPU_RESP_OK_NODATA);

        // 2. ATTACH_BACKING
        let mut c2 = vec![0u8; 48];
        c2[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        c2[24..28].copy_from_slice(&1u32.to_le_bytes());
        c2[28..32].copy_from_slice(&1u32.to_le_bytes());
        c2[32..40].copy_from_slice(&(fb_addr as u64).to_le_bytes());
        c2[40..44].copy_from_slice(&32u32.to_le_bytes());
        assert_eq!(send(&c2), VIRTIO_GPU_RESP_OK_NODATA);

        // 3. SET_SCANOUT (res_id=1)
        let mut c3 = vec![0u8; 48];
        c3[0..4].copy_from_slice(&VIRTIO_GPU_CMD_SET_SCANOUT.to_le_bytes());
        c3[44..48].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(send(&c3), VIRTIO_GPU_RESP_OK_NODATA);

        // 4. TRANSFER_TO_HOST_2D
        let mut c4 = vec![0u8; 56];
        c4[0..4].copy_from_slice(&VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D.to_le_bytes());
        c4[48..52].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(send(&c4), VIRTIO_GPU_RESP_OK_NODATA);

        // 5. RESOURCE_FLUSH
        let mut c5 = vec![0u8; 44];
        c5[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_FLUSH.to_le_bytes());
        c5[40..44].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(send(&c5), VIRTIO_GPU_RESP_OK_NODATA);

        let frame = shared.lock().unwrap().clone().unwrap();
        assert_eq!(frame.width, 4);
        assert_eq!(frame.height, 2);
        assert_eq!(frame.pixels, vec![0x00FF_0000; 8]);
    }

    fn write_desc(ram: &mut [u8], base: usize, idx: usize, addr: u64, len: u32, flags: u16, next: u16) {
        let off = base + idx * 16;
        ram[off..off + 8].copy_from_slice(&addr.to_le_bytes());
        ram[off + 8..off + 12].copy_from_slice(&len.to_le_bytes());
        ram[off + 12..off + 14].copy_from_slice(&flags.to_le_bytes());
        ram[off + 14..off + 16].copy_from_slice(&next.to_le_bytes());
    }
}
