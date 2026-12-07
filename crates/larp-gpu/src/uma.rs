//! Unified memory hosts: APUs (the ROG Ally X's Ryzen Z1 Extreme, the ROG Xbox Ally X's Ryzen AI
//! Z2 Extreme, other handhelds and thin laptops), where the GPU has no memory of its own and reads
//! the same RAM the CPU does, as on the console.
//!
//! Three things live here:
//!
//! - **Detection** ([`detect`]): what the host device says of its memory
//!   (`D3D12_FEATURE_ARCHITECTURE1`: `UMA`, `CacheCoherentUMA`) and which APU it is
//!   (`crate::amdgen::apu`), asked once when the host device is made and logged.
//! - **The memory budget** ([`budget_cap`]): on a discrete card the "card's memory" the layer
//!   budgets is VRAM and the title's CPU memory is elsewhere. On an APU both come out of the one
//!   pool of RAM, and the system's budget for the GPU is most of it, so the layer would let its
//!   GPU side grow into the memory the title and the layer's own CPU copies need. On a UMA host
//!   the budget is capped ([`budget_cap`], `LARP_UMA_BUDGET_MB`).
//! - **The zero-copy probe** ([`probe`], `larp uma-probe`): whether this host can let the GPU read
//!   memory the CPU allocated, in place, with no copy (`ID3D12Device3::OpenExistingHeapFromAddress`
//!   and `OpenExistingHeapFromFileMapping`, the latter over a pagefile-backed section like the
//!   ones `larp_hle` xmem backs the title's physical pages with), whether the GPU then sees CPU
//!   writes made after the heap was opened (coherence), and at what bandwidth the GPU reads such
//!   memory compared with its own heaps. That is the measurement the "direct-mapped title memory"
//!   path (no write watching, no per-frame copies of title buffers) needs before it is built: on a
//!   discrete card such memory is read over PCIe and is slow, on an APU it is the same RAM.

use std::sync::OnceLock;
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

use crate::amdgen::Apu;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// What the host device said of its memory.
#[derive(Debug, Clone, Copy, Default)]
pub struct Arch {
    /// The GPU's memory is the CPU's.
    pub uma: bool,
    /// And the GPU sees the CPU's caches (write-back memory is coherent both ways).
    pub cache_coherent: bool,
    /// The AMD APU the table knows, if it is one.
    apu: Option<Apu>,
    /// The RAM the firmware sets aside for the GPU alone (Armoury Crate's "GPU memory"), bytes:
    /// the adapter's dedicated video memory. Windows does not see it.
    carve_out: u64,
}

static ARCH: OnceLock<Arch> = OnceLock::new();

/// Asks `device` once what its memory is; `ids` the adapter's PCI vendor and device ids.
pub(crate) fn detect(device: &ID3D12Device, ids: Option<(u32, u32)>) -> Arch {
    *ARCH.get_or_init(|| {
        let mut a = D3D12_FEATURE_DATA_ARCHITECTURE1 { NodeIndex: 0, ..Default::default() };
        // SAFETY: a plain query into a structure of its size.
        let asked = unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE1, (&raw mut a).cast(), size_of_val(&a) as u32)
        };
        let apu = ids.filter(|&(vendor, _)| vendor == 0x1002).and_then(|(_, device)| crate::amdgen::apu(device));
        // SAFETY: plain queries of the device's own adapter.
        let carve_out = unsafe {
            CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
                .and_then(|a| a.GetDesc1())
                .map_or(0, |d| d.DedicatedVideoMemory as u64)
        };
        let arch = Arch {
            uma: asked.is_ok() && a.UMA.as_bool(),
            cache_coherent: asked.is_ok() && a.CacheCoherentUMA.as_bool(),
            apu,
            carve_out,
        };
        if arch.uma {
            tracing::info!(
                cache_coherent = arch.cache_coherent,
                apu = apu.map_or("not in the table", Apu::name),
                "host device: unified memory (an APU: the GPU reads the CPU's RAM, as on the console); the layer's GPU memory budget is capped so the title's own memory keeps room (LARP_UMA_BUDGET_MB)"
            );
        }
        arch
    })
}

/// What [`detect`] found; all false before the host device is made.
pub fn arch() -> Arch {
    ARCH.get().copied().unwrap_or_default()
}

/// Whether the host GPU reads the CPU's RAM (an APU).
pub fn is_uma() -> bool {
    arch().uma
}

/// The RAM installed in the PC, in bytes, the GPU's carve-out included (on an APU Windows'
/// own count leaves the carve-out out: 12 GB of a 24 GB ROG Ally X set to 12 GB of GPU memory).
pub(crate) fn installed_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::GetPhysicallyInstalledSystemMemory;
    let mut kib = 0u64;
    // SAFETY: one u64 the call fills in.
    (unsafe { GetPhysicallyInstalledSystemMemory(&mut kib) } != 0 && kib > 0).then_some(kib << 10).or_else(physical_ram)
}

/// The RAM Windows has, in bytes (on an APU: less the GPU's carve-out).
pub(crate) fn physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some(m.ullTotalPhys)
}

/// The cap on the layer's GPU memory budget on a unified memory host, in bytes, from the
/// installed RAM `ram` and the GPU's carve-out `carve_out`: `LARP_UMA_BUDGET_MB` where set (0: no
/// cap), else half the RAM or the carve-out, whichever is more (memory set aside for the GPU is
/// of no use to anything else), at least 6 GiB (a Series S's title reads about 7 GB of its 10; below 6 GiB its streaming starves).
/// 24 GB (ROG Ally X): 12 GB for graphics, 12 GB left to Windows and the CPU side. 16 GB (ROG
/// Ally): 8 GB. A ceiling, not a reservation: the layer takes only what it uses. `None`: no cap.
pub(crate) fn budget_cap_for(ram: u64, carve_out: u64, asked_mb: Option<u64>) -> Option<u64> {
    match asked_mb {
        Some(0) => None,
        Some(mb) => Some(mb * MIB),
        None => Some((ram / 2).max(carve_out).max(6 * GIB)),
    }
}

/// [`budget_cap_for`] for this host: `None` on a discrete card.
pub(crate) fn budget_cap() -> Option<u64> {
    static CAP: OnceLock<Option<u64>> = OnceLock::new();
    // Not decided (nor held) before the host device has said what its memory is.
    ARCH.get()?;
    *CAP.get_or_init(|| {
        if !is_uma() {
            return None;
        }
        let asked = std::env::var("LARP_UMA_BUDGET_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        let cap = budget_cap_for(installed_ram()?, arch().carve_out, asked);
        match cap {
            Some(c) => tracing::info!(
                cap_mb = c >> 20,
                installed_mb = installed_ram().unwrap_or(0) >> 20,
                windows_mb = physical_ram().unwrap_or(0) >> 20,
                carve_out_mb = arch().carve_out >> 20,
                "card memory: unified memory host, the layer's GPU budget is capped (LARP_UMA_BUDGET_MB; 0 for none)"
            ),
            None => tracing::info!("card memory: unified memory host, no cap (LARP_UMA_BUDGET_MB=0)"),
        }
        cap
    })
}

// ---------------------------------------------------------------------------------------------
// The zero-copy probe (`larp uma-probe`).
// ---------------------------------------------------------------------------------------------

/// The test buffer's size: big enough that a copy of it is timed in milliseconds.
const PROBE: u64 = 64 * MIB;
/// Copies timed per source.
const ROUNDS: u32 = 8;

fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

fn committed(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, size: u64, state: D3D12_RESOURCE_STATES) -> anyhow::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_desc(size, D3D12_RESOURCE_FLAG_NONE), state, None, &mut made)?;
    }
    made.ok_or_else(|| anyhow::anyhow!("no buffer"))
}

/// A buffer over the whole of `heap`, an opened existing heap (cross-adapter, buffers only).
fn over(device: &ID3D12Device, heap: &ID3D12Heap, size: u64) -> anyhow::Result<ID3D12Resource> {
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a buffer the size of the heap at its start.
    unsafe {
        device.CreatePlacedResource(
            heap,
            0,
            &buffer_desc(size, D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER),
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut made,
        )?;
    }
    made.ok_or_else(|| anyhow::anyhow!("no buffer over the opened heap"))
}

/// One queue, list, fence and timestamp heap for the probe's copies.
struct Bench {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    sent: u64,
    stamps: ID3D12QueryHeap,
    stamps_back: ID3D12Resource,
    frequency: u64,
    target: ID3D12Resource,
    check: ID3D12Resource,
}

impl Bench {
    fn new(device: &ID3D12Device) -> anyhow::Result<Bench> {
        // SAFETY: plain object creation on a live device.
        unsafe {
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let mut stamps: Option<ID3D12QueryHeap> = None;
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
                &mut stamps,
            )?;
            Ok(Bench {
                device: device.clone(),
                frequency: queue.GetTimestampFrequency()?,
                queue,
                allocator,
                list,
                fence,
                sent: 0,
                stamps: stamps.ok_or_else(|| anyhow::anyhow!("no query heap"))?,
                stamps_back: committed(device, D3D12_HEAP_TYPE_READBACK, 16, D3D12_RESOURCE_STATE_COPY_DEST)?,
                target: committed(device, D3D12_HEAP_TYPE_DEFAULT, PROBE, D3D12_RESOURCE_STATE_COMMON)?,
                check: committed(device, D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_STATE_COPY_DEST)?,
            })
        }
    }

    /// Runs what `record` records and waits for it.
    fn run(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> anyhow::Result<()> {
        // SAFETY: the list is closed and the previous run finished (each run waits); every
        // resource recorded lives in `self` or the caller through the wait.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            record(&self.list);
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            self.sent += 1;
            self.queue.Signal(&self.fence, self.sent)?;
            if self.fence.GetCompletedValue() < self.sent {
                let event = CreateEventW(None, false, false, None)?;
                self.fence.SetEventOnCompletion(self.sent, event)?;
                let waited = WaitForSingleObject(event, 30_000);
                CloseHandle(event)?;
                anyhow::ensure!(waited == WAIT_OBJECT_0, "the GPU did not finish within 30 s");
            }
            self.device.GetDeviceRemovedReason()?;
        }
        Ok(())
    }

    /// GPU read bandwidth from `source` (its first [`PROBE`] bytes), in GB/s: [`ROUNDS`] copies
    /// into a buffer of the GPU's own, timed by the GPU.
    fn read_rate(&mut self, source: &ID3D12Resource) -> anyhow::Result<f64> {
        let (target, stamps, back) = (self.target.clone(), self.stamps.clone(), self.stamps_back.clone());
        self.run(|list| {
            // SAFETY: recording into an open list; buffers are promoted from COMMON implicitly.
            unsafe {
                list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for _ in 0..ROUNDS {
                    list.CopyBufferRegion(&target, 0, source, 0, PROBE);
                }
                list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            }
        })?;
        let mut at = std::ptr::null_mut();
        // SAFETY: a read-back buffer of 16 bytes the GPU has finished writing.
        let ticks = unsafe {
            self.stamps_back.Map(0, None, Some(&mut at))?;
            let t = std::ptr::read_unaligned(at.cast::<[u64; 2]>());
            self.stamps_back.Unmap(0, None);
            t
        };
        let seconds = ticks[1].saturating_sub(ticks[0]) as f64 / self.frequency.max(1) as f64;
        Ok(if seconds > 0.0 { (PROBE * u64::from(ROUNDS)) as f64 / seconds / 1e9 } else { 0.0 })
    }

    /// The first 4 KiB of `source` as the GPU reads it now.
    fn gpu_sees(&mut self, source: &ID3D12Resource) -> anyhow::Result<Vec<u8>> {
        let check = self.check.clone();
        // SAFETY: recording into an open list.
        self.run(|list| unsafe { list.CopyBufferRegion(&check, 0, source, 0, 4096) })?;
        let mut at = std::ptr::null_mut();
        // SAFETY: a read-back buffer of 4 KiB the GPU has finished writing.
        unsafe {
            self.check.Map(0, None, Some(&mut at))?;
            let bytes = std::slice::from_raw_parts(at.cast::<u8>(), 4096).to_vec();
            self.check.Unmap(0, None);
            Ok(bytes)
        }
    }
}

/// Fills `at` (`len` bytes) with a pattern of `seed`.
fn fill(at: *mut u8, len: usize, seed: u8) {
    // SAFETY: the caller's `len` bytes at `at`, writable.
    let bytes = unsafe { std::slice::from_raw_parts_mut(at, len) };
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(31).wrapping_add(seed);
    }
}

fn pattern_ok(seen: &[u8], seed: u8) -> bool {
    seen.iter().enumerate().all(|(i, &b)| b == (i as u8).wrapping_mul(31).wrapping_add(seed))
}

/// What one zero-copy route gave.
struct Route {
    name: &'static str,
    opened: Result<(), String>,
    first_read_ok: bool,
    coherent: bool,
    rate: f64,
}

/// Opens memory at `at` (the CPU's, `PROBE` bytes, filled with seed 1) with `open`, and checks
/// that the GPU reads it, then that it reads a CPU write made after the opening with no copy.
fn route(
    bench: &mut Bench,
    name: &'static str,
    at: *mut u8,
    open: impl FnOnce(&ID3D12Device3) -> windows::core::Result<ID3D12Heap>,
) -> Route {
    let mut r = Route { name, opened: Ok(()), first_read_ok: false, coherent: false, rate: 0.0 };
    let device3 = match bench.device.cast::<ID3D12Device3>() {
        Ok(d) => d,
        Err(e) => {
            r.opened = Err(format!("no ID3D12Device3: {e}"));
            return r;
        }
    };
    let heap = match open(&device3) {
        Ok(h) => h,
        Err(e) => {
            r.opened = Err(e.to_string());
            return r;
        }
    };
    let buffer = match over(&bench.device, &heap, PROBE) {
        Ok(b) => b,
        Err(e) => {
            r.opened = Err(format!("opened, but no buffer over it: {e}"));
            return r;
        }
    };
    r.first_read_ok = bench.gpu_sees(&buffer).is_ok_and(|s| pattern_ok(&s, 1));
    // The CPU writes again, as the title does every frame; nothing is copied.
    fill(at, 4096, 7);
    r.coherent = bench.gpu_sees(&buffer).is_ok_and(|s| pattern_ok(&s, 7));
    r.rate = bench.read_rate(&buffer).unwrap_or(0.0);
    r
}

/// `larp uma-probe`: what this PC offers the direct-mapped path, as text for the console.
pub fn probe() -> anyhow::Result<String> {
    use std::fmt::Write;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE,
        SEC_COMMIT, UnmapViewOfFile, VirtualAlloc, VirtualFree,
    };

    let mut out = String::new();
    // SAFETY: the layer's own adapter choice; plain device creation.
    let device = unsafe { crate::host::create_host_device() }?;
    // SAFETY: plain queries.
    let (name, ids, budgets) = unsafe {
        let factory = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapter: IDXGIAdapter3 = factory.EnumAdapterByLuid(device.GetAdapterLuid())?;
        let d = adapter.GetDesc1()?;
        let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let _ = adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own);
        let _ = adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared);
        (
            String::from_utf16_lossy(&d.Description[..end]),
            (d.VendorId, d.DeviceId),
            (own.Budget, shared.Budget, d.DedicatedVideoMemory as u64),
        )
    };
    let arch = detect(&device, Some(ids));
    let upload_heap = {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        // SAFETY: a plain query into a structure of its size.
        unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut o).cast(), size_of_val(&o) as u32) }
            .is_ok()
            && o.GPUUploadHeapSupported.as_bool()
    };
    let ram = installed_ram().unwrap_or(0);
    let windows_ram = physical_ram().unwrap_or(0);
    writeln!(out, "adapter            {name} ({:04x}:{:04x})", ids.0, ids.1)?;
    writeln!(out, "APU                {}", arch.apu.map_or("not in the table", Apu::name))?;
    writeln!(out, "unified memory     {} (cache coherent: {})", arch.uma, arch.cache_coherent)?;
    writeln!(out, "GPU upload heaps   {upload_heap}")?;
    writeln!(
        out,
        "memory             installed {} MB, Windows sees {} MB; GPU local budget {} MB, non-local {} MB, dedicated (carve-out) {} MB",
        ram >> 20,
        windows_ram >> 20,
        budgets.0 >> 20,
        budgets.1 >> 20,
        budgets.2 >> 20
    )?;
    if arch.uma {
        writeln!(
            out,
            "layer GPU budget   capped at {} MB (LARP_UMA_BUDGET_MB overrides; 0: no cap)",
            budget_cap_for(ram, arch.carve_out, std::env::var("LARP_UMA_BUDGET_MB").ok().and_then(|v| v.trim().parse().ok()))
                .map_or(0, |b| b >> 20)
        )?;
    }

    if arch.uma && windows_ram > 0 && windows_ram < 14 * GIB && arch.carve_out > 4 * GIB {
        writeln!(
            out,
            "warning            the GPU carve-out ({} MB) leaves Windows {} MB for itself, the title's own memory and the layer: likely too little (paging, stutter, crashes). Set the GPU memory in Armoury Crate to Auto or 4 GB: the GPU takes shared memory beyond it as it needs, up to the layer's cap.",
            arch.carve_out >> 20,
            windows_ram >> 20
        )?;
    }

    let mut bench = Bench::new(&device)?;

    // Baselines: what the layer reads from today.
    let default_buf = committed(&device, D3D12_HEAP_TYPE_DEFAULT, PROBE, D3D12_RESOURCE_STATE_COMMON)?;
    let upload_buf = committed(&device, D3D12_HEAP_TYPE_UPLOAD, PROBE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
    let mut mapped = std::ptr::null_mut();
    // SAFETY: an upload buffer of PROBE bytes, mapped whole for writing.
    unsafe { upload_buf.Map(0, None, Some(&mut mapped))? };
    let source = vec![1u8; PROBE as usize];
    let started = Instant::now();
    for _ in 0..ROUNDS {
        // SAFETY: PROBE bytes each side.
        unsafe { std::ptr::copy_nonoverlapping(source.as_ptr(), mapped.cast::<u8>(), PROBE as usize) };
    }
    let cpu_copy = (PROBE * u64::from(ROUNDS)) as f64 / started.elapsed().as_secs_f64() / 1e9;
    let default_rate = bench.read_rate(&default_buf)?;
    let upload_rate = bench.read_rate(&upload_buf)?;

    // Route 1: memory the CPU allocated (VirtualAlloc), opened in place.
    // SAFETY: a fresh committed allocation of PROBE bytes (64 KiB aligned), released below.
    let alloc = unsafe { VirtualAlloc(std::ptr::null(), PROBE as usize, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) }.cast::<u8>();
    anyhow::ensure!(!alloc.is_null(), "VirtualAlloc of {} MB failed", PROBE >> 20);
    fill(alloc, PROBE as usize, 1);
    // SAFETY: `alloc` stays allocated until the heap and buffer over it are gone (end of `route`).
    let by_address = route(&mut bench, "OpenExistingHeapFromAddress (VirtualAlloc)", alloc, |d| unsafe {
        d.OpenExistingHeapFromAddress::<ID3D12Heap>(alloc.cast_const().cast())
    });

    // Route 2: a pagefile-backed section, as the title's physical pages are (larp_hle xmem).
    // SAFETY: plain section creation and a view of it, both released below.
    let section = unsafe {
        CreateFileMappingW(
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE | SEC_COMMIT,
            (PROBE >> 32) as u32,
            PROBE as u32,
            std::ptr::null(),
        )
    };
    let by_section = if section.is_null() {
        Route { name: "OpenExistingHeapFromFileMapping (section)", opened: Err("CreateFileMappingW failed".into()), first_read_ok: false, coherent: false, rate: 0.0 }
    } else {
        // SAFETY: a view of the whole section, unmapped below.
        let view = unsafe { MapViewOfFile(section, FILE_MAP_ALL_ACCESS, 0, 0, PROBE as usize) };
        let at = view.Value.cast::<u8>();
        let r = if at.is_null() {
            Route { name: "OpenExistingHeapFromFileMapping (section)", opened: Err("MapViewOfFile failed".into()), first_read_ok: false, coherent: false, rate: 0.0 }
        } else {
            fill(at, PROBE as usize, 1);
            // SAFETY: the section handle is live through the call; the heap holds its own reference.
            route(&mut bench, "OpenExistingHeapFromFileMapping (section)", at, |d| unsafe {
                d.OpenExistingHeapFromFileMapping::<ID3D12Heap>(HANDLE(section))
            })
        };
        // SAFETY: our view and handle; the GPU is idle (every run waits).
        unsafe {
            if !at.is_null() {
                UnmapViewOfFile(view);
            }
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
        r
    };
    // SAFETY: our allocation; the GPU is idle and nothing over it is alive.
    unsafe { VirtualFree(alloc.cast(), 0, MEM_RELEASE) };

    writeln!(out)?;
    writeln!(out, "GPU reads, {} MB x {ROUNDS} copies, timed by the GPU:", PROBE >> 20)?;
    writeln!(out, "  GPU's own heap (DEFAULT)                     {default_rate:7.1} GB/s")?;
    writeln!(out, "  upload heap (today's copies of title data)   {upload_rate:7.1} GB/s")?;
    writeln!(out, "CPU fill of an upload buffer (today's per-frame copy cost) {cpu_copy:7.1} GB/s")?;
    writeln!(out)?;
    let mut usable = false;
    for r in [&by_address, &by_section] {
        match &r.opened {
            Err(e) => writeln!(out, "{}: refused ({e})", r.name)?,
            Ok(()) => {
                writeln!(
                    out,
                    "{}: opened; GPU reads CPU data: {}; sees a later CPU write with no copy: {}; GPU read {:.1} GB/s ({:.0}% of its own heap)",
                    r.name,
                    r.first_read_ok,
                    r.coherent,
                    r.rate,
                    if default_rate > 0.0 { r.rate / default_rate * 100.0 } else { 0.0 }
                )?;
                usable |= r.first_read_ok && r.coherent;
            }
        }
    }
    writeln!(out)?;
    writeln!(
        out,
        "verdict: {}",
        match (usable, arch.uma) {
            (true, true) => "zero-copy works here. Title memory could be read by the GPU in place: no write watching and no per-frame copies of title buffers. Post this output in the fork's issue for the direct-mapped path.",
            (true, false) => "zero-copy opens, but this GPU has its own memory: in-place reads cross the bus (see the rate). Useful only for small, often-written buffers.",
            (false, _) => "zero-copy is not available on this driver; the layer keeps copying title memory.",
        }
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_caps() {
        // ROG Ally X: 24 GB, 12 for graphics, whatever the carve-out up to 12.
        assert_eq!(budget_cap_for(24 * GIB, 4 * GIB, None), Some(12 * GIB));
        assert_eq!(budget_cap_for(24 * GIB, 12 * GIB, None), Some(12 * GIB));
        // A carve-out above half: all of it.
        assert_eq!(budget_cap_for(24 * GIB, 16 * GIB, None), Some(16 * GIB));
        // ROG Ally: 16 GB.
        assert_eq!(budget_cap_for(16 * GIB, 0, None), Some(8 * GIB));
        // The floor.
        assert_eq!(budget_cap_for(8 * GIB, 0, None), Some(6 * GIB));
        assert_eq!(budget_cap_for(24 * GIB, 0, Some(0)), None);
        assert_eq!(budget_cap_for(24 * GIB, 0, Some(7000)), Some(7000 * MIB));
    }

    #[test]
    fn pattern_round_trip() {
        let mut v = vec![0u8; 4096];
        fill(v.as_mut_ptr(), v.len(), 7);
        assert!(pattern_ok(&v, 7));
        assert!(!pattern_ok(&v, 1));
    }
}
