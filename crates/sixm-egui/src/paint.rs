//! egui's triangles drawn into the back buffer on its way to the screen.
//!
//! One pipeline per back buffer format, the textures egui asks for kept as
//! pixels here and sent whole when they change, and vertices in a ring of
//! upload buffers. Colours are blended as egui expects (premultiplied, in
//! gamma space) on the 8 and 10 bit formats; on the scRGB format they are
//! made linear first, with white at 200 nits.
//!
//! How bright to draw on each back buffer format follows GotTwoApples'
//! `gottwoapples-mp-ui/src/renderer.rs` by TideOPL (GPL-3.0-or-later).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use egui::epaint::{ImageData, Primitive, Vertex};
use egui::{TextureId, TexturesDelta};
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_core::{HRESULT, IUnknown, Interface, PCSTR, s};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

use crate::hook;

const SLOTS: usize = 4;
/// Textures the interface can have at once.
const TEXTURES: u32 = 64;

const SHADER: &str = r"
cbuffer Frame : register(b0) { float2 screen; float linear_out; float scale; };
Texture2D image : register(t0);
SamplerState smooth : register(s0);
struct In { float2 pos : POSITION; float2 uv : TEXCOORD0; float4 colour : COLOR0; };
struct Out { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; float4 colour : COLOR0; };
Out vs(In v) {
    Out o;
    o.pos = float4(v.pos.x / screen.x * 2.0 - 1.0, 1.0 - v.pos.y / screen.y * 2.0, 0.0, 1.0);
    o.uv = v.uv;
    o.colour = v.colour;
    return o;
}
float4 ps(Out i) : SV_TARGET {
    float4 c = i.colour * image.Sample(smooth, i.uv);
    if (linear_out > 0.5) {
        float a = max(c.a, 0.00001);
        c.rgb = pow(saturate(c.rgb / a), 2.2) * c.a;
    }
    c.rgb *= scale;
    return c;
}
";

struct Slot {
    allocator: ID3D12CommandAllocator,
    vertices: Option<(ID3D12Resource, u64)>,
    indices: Option<(ID3D12Resource, u64)>,
    /// Buffers the frame's texture changes were sent from.
    sent: Vec<ID3D12Resource>,
    /// Texture views given up in this frame: earlier frames still in flight
    /// may read them, so they are free again only when this slot comes
    /// round (its frame, and so every one before it, done).
    freed: Vec<u32>,
    done: u64,
}

struct Texture {
    resource: ID3D12Resource,
    size: [usize; 2],
    place: u32,
    /// Whether a frame sending its pixels has gone to the queue: until then
    /// it is still in the copy state it was made in, holds nothing, and is
    /// not drawn.
    filled: bool,
}

struct Gpu {
    queue: usize,
    format: DXGI_FORMAT,
    device: ID3D12Device,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
    targets: ID3D12DescriptorHeap,
    views: ID3D12DescriptorHeap,
    view_size: usize,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    /// The value the next frame will signal.
    next: u64,
    /// The last value really signalled: what to wait for. A frame that
    /// failed raised `next` but signalled nothing, and a wait for a value
    /// never signalled would never return.
    signalled: u64,
    slots: Vec<Slot>,
    textures: HashMap<TextureId, Texture>,
    free: Vec<u32>,
}

/// A texture's pixels as egui last described them.
struct Image {
    size: [usize; 2],
    pixels: Vec<u8>,
}

#[derive(Default)]
struct Painter {
    gpu: Option<Gpu>,
    images: HashMap<TextureId, Image>,
    /// Images changed since they were last sent.
    changed: HashSet<TextureId>,
}

// SAFETY: D3D12 objects may be used from any thread; the mutex serialises us.
unsafe impl Send for Painter {}

static PAINTER: Mutex<Option<Painter>> = Mutex::new(None);

pub fn release() {
    let mut held = PAINTER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(gpu) = held.as_mut().and_then(|p| p.gpu.as_mut()) {
        gpu.wait(gpu.signalled);
    }
    *held = None;
}

/// egui's change applied to the pixels kept.
fn apply(
    images: &mut HashMap<TextureId, Image>,
    changed: &mut HashSet<TextureId>,
    delta: &TexturesDelta,
) {
    for (&id, deltas) in &delta.set {
        for d in deltas {
            let ImageData::Color(image) = &d.image;
            let [w, h] = image.resolution();
            let bytes: Vec<u8> = image.pixels().iter().flat_map(|c| c.to_array()).collect();
            match d.pos {
                None => {
                    images.insert(
                        id,
                        Image {
                            size: [w, h],
                            pixels: bytes,
                        },
                    );
                }
                Some([x, y]) => {
                    let Some(whole) = images.get_mut(&id) else {
                        continue;
                    };
                    if x + w > whole.size[0] || y + h > whole.size[1] {
                        continue;
                    }
                    for row in 0..h {
                        let to = ((y + row) * whole.size[0] + x) * 4;
                        whole.pixels[to..to + w * 4]
                            .copy_from_slice(&bytes[row * w * 4..(row + 1) * w * 4]);
                    }
                }
            }
            changed.insert(id);
        }
    }
    for &id in &delta.free {
        images.remove(&id);
        changed.insert(id);
    }
}

/// Each changed texture handed to `send`, which tells whether it went out
/// (false: not now, kept for a later frame). Those that did are taken off
/// `changed` only once their frame is on the queue ([`settle`]): an error
/// stops the lot and leaves `changed` as it was, so a frame that fails sends
/// them all again.
fn send_changes<E>(
    changed: &HashSet<TextureId>,
    mut send: impl FnMut(TextureId) -> Result<bool, E>,
) -> Result<Vec<TextureId>, E> {
    let mut sent = Vec::new();
    for &id in changed {
        if send(id)? {
            sent.push(id);
        }
    }
    Ok(sent)
}

/// Takes the textures a frame sent off `changed`, once it is on the queue.
fn settle(changed: &mut HashSet<TextureId>, sent: &[TextureId]) {
    for id in sent {
        changed.remove(id);
    }
}

type Compile = unsafe extern "system" fn(
    *const c_void,
    usize,
    PCSTR,
    *const c_void,
    *const c_void,
    PCSTR,
    PCSTR,
    u32,
    u32,
    *mut *mut c_void,
    *mut *mut c_void,
) -> HRESULT;

/// The shader compiler Windows carries, loaded when a pipeline is made (so
/// the mod loads without it) and let go of after. The blobs it makes are its
/// own objects: they are dropped before it.
struct Compiler {
    library: HMODULE,
    compile: Compile,
}

impl Compiler {
    unsafe fn load() -> Result<Self, String> {
        // SAFETY: loading a system library by name; let go of in `drop`.
        unsafe {
            let library = LoadLibraryA(c"d3dcompiler_47.dll".as_ptr().cast());
            if library.is_null() {
                return Err("no d3dcompiler_47.dll".into());
            }
            let Some(found) = GetProcAddress(library, c"D3DCompile".as_ptr().cast()) else {
                FreeLibrary(library);
                return Err("no D3DCompile".into());
            };
            Ok(Self {
                library,
                compile: std::mem::transmute::<unsafe extern "system" fn() -> isize, Compile>(
                    found,
                ),
            })
        }
    }

    /// The shader's `entry` built for `target`.
    unsafe fn compile(&self, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
        // SAFETY: D3DCompile as documented, on a source of our own.
        unsafe { compile(self.compile, entry, target) }
    }
}

impl Drop for Compiler {
    fn drop(&mut self) {
        // SAFETY: the reference taken in `load`; no blob of its is left.
        unsafe { FreeLibrary(self.library) };
    }
}

unsafe fn compile(compile: Compile, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
    // SAFETY: D3DCompile as documented, on a source of our own.
    unsafe {
        let (mut code, mut errors) = (std::ptr::null_mut(), std::ptr::null_mut());
        let result = compile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            PCSTR::null(),
            std::ptr::null(),
            std::ptr::null(),
            entry,
            target,
            0,
            0,
            &mut code,
            &mut errors,
        );
        if !errors.is_null() {
            drop(ID3DBlob::from_raw(errors));
        }
        if result.is_err() || code.is_null() {
            return Err(format!("shader not compiled: {result:?}"));
        }
        Ok(ID3DBlob::from_raw(code))
    }
}

/// The format to draw with: the back buffer's, without its sRGB encoding.
fn plain(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => DXGI_FORMAT_B8G8R8A8_UNORM,
        other => other,
    }
}

/// Whether colours are made linear for `format`, and what they are scaled by.
fn colours(format: DXGI_FORMAT) -> (f32, f32) {
    match format {
        // scRGB: linear, 1.0 is 80 nits.
        DXGI_FORMAT_R16G16B16A16_FLOAT => (1.0, 2.5),
        // HDR10 expects PQ: scaled down so white is not at full brightness.
        DXGI_FORMAT_R10G10B10A2_UNORM => (0.0, 0.75),
        _ => (0.0, 1.0),
    }
}

fn buffer(device: &ID3D12Device, size: u64) -> windows_core::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a buffer of our own on the game's device.
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut made,
        )?
    };
    made.ok_or_else(|| windows_core::Error::from_hresult(HRESULT(-1)))
}

fn barrier(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer in a struct that is never dropped.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: 0,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

impl Gpu {
    unsafe fn new(queue: &ID3D12CommandQueue, format: DXGI_FORMAT) -> Result<Self, String> {
        let text = |e: windows_core::Error| e.to_string();
        // SAFETY: objects of our own on the game's device.
        unsafe {
            let mut device: Option<ID3D12Device> = None;
            queue.GetDevice(&mut device).map_err(text)?;
            let device = device.ok_or("the queue has no device")?;

            let ranges = [D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            }];
            let parameters = [
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            ShaderRegister: 0,
                            RegisterSpace: 0,
                            Num32BitValues: 4,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: ranges.as_ptr(),
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                },
            ];
            let samplers = [D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                MaxLOD: f32::MAX,
                ShaderRegister: 0,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                ..Default::default()
            }];
            let described = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: parameters.len() as u32,
                pParameters: parameters.as_ptr(),
                NumStaticSamplers: 1,
                pStaticSamplers: samplers.as_ptr(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            };
            let mut blob: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&described, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
                .map_err(text)?;
            let blob = blob.ok_or("no root signature")?;
            let root: ID3D12RootSignature = device
                .CreateRootSignature(
                    0,
                    std::slice::from_raw_parts(
                        blob.GetBufferPointer().cast::<u8>(),
                        blob.GetBufferSize(),
                    ),
                )
                .map_err(text)?;

            let compiler = Compiler::load()?;
            let (vertex, pixel) = (
                compiler.compile(s!("vs"), s!("vs_5_0"))?,
                compiler.compile(s!("ps"), s!("ps_5_0"))?,
            );
            let layout = [
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: s!("POSITION"),
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    AlignedByteOffset: 0,
                    ..Default::default()
                },
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: s!("TEXCOORD"),
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    AlignedByteOffset: 8,
                    ..Default::default()
                },
                D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: s!("COLOR"),
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    AlignedByteOffset: 16,
                    ..Default::default()
                },
            ];
            let mut blend = D3D12_BLEND_DESC::default();
            blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D12_BLEND_ONE,
                DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D12_BLEND_OP_ADD,
                SrcBlendAlpha: D3D12_BLEND_ONE,
                DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D12_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
                ..Default::default()
            };
            let mut formats = [DXGI_FORMAT_UNKNOWN; 8];
            formats[0] = plain(format);
            let pipeline_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: vertex.GetBufferPointer(),
                    BytecodeLength: vertex.GetBufferSize(),
                },
                PS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: pixel.GetBufferPointer(),
                    BytecodeLength: pixel.GetBufferSize(),
                },
                BlendState: blend,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                InputLayout: D3D12_INPUT_LAYOUT_DESC {
                    pInputElementDescs: layout.as_ptr(),
                    NumElements: layout.len() as u32,
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: formats,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState = device
                .CreateGraphicsPipelineState(&pipeline_desc)
                .map_err(text)?;
            // The compiler's blobs, then the compiler.
            drop((vertex, pixel));
            drop(compiler);

            let targets: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .map_err(text)?;
            let views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: TEXTURES,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .map_err(text)?;
            let view_size = device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;

            let mut slots = Vec::new();
            for _ in 0..SLOTS {
                slots.push(Slot {
                    allocator: device
                        .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                        .map_err(text)?,
                    vertices: None,
                    indices: None,
                    sent: Vec::new(),
                    freed: Vec::new(),
                    done: 0,
                });
            }
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &slots[0].allocator, None)
                .map_err(text)?;
            list.Close().map_err(text)?;
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(text)?;
            Ok(Self {
                queue: queue.as_raw() as usize,
                format,
                device,
                root,
                pipeline,
                targets,
                views,
                view_size,
                list,
                fence,
                next: 0,
                signalled: 0,
                slots,
                textures: HashMap::new(),
                free: (0..TEXTURES).rev().collect(),
            })
        }
    }

    /// Returns once the queue has finished the work signalled as `value`.
    fn wait(&self, value: u64) {
        // SAFETY: our own fence. No event: the call returns when the value is reached.
        unsafe {
            if self.fence.GetCompletedValue() < value {
                let _ = self.fence.SetEventOnCompletion(value, HANDLE::default());
            }
        }
    }

    /// Sends `image` whole to its texture, made anew if its size changed.
    /// False if it could not be sent now (no view free), to try again later.
    unsafe fn send(
        &mut self,
        slot: usize,
        id: TextureId,
        image: &Image,
    ) -> windows_core::Result<bool> {
        // SAFETY: resources of our own; the copy lies inside the texture.
        unsafe {
            let [w, h] = image.size;
            let fresh = self.textures.get(&id).is_none_or(|t| t.size != image.size);
            if fresh {
                // Always a view of its own: frames in flight may still read
                // the old one, which is not written over.
                let Some(place) = self.free.pop() else {
                    return Ok(false);
                };
                if let Some(old) = self.textures.remove(&id) {
                    // Still in use by frames in flight: kept until this slot comes round again.
                    self.slots[slot].sent.push(old.resource);
                    self.slots[slot].freed.push(old.place);
                }
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: w as u64,
                    Height: h as u32,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                };
                let heap = D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                };
                let mut made: Option<ID3D12Resource> = None;
                let result = self.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut made,
                );
                let Some(resource) = made.filter(|_| result.is_ok()) else {
                    self.free.push(place);
                    result?;
                    return Ok(false);
                };
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: self.views.GetCPUDescriptorHandleForHeapStart().ptr
                        + place as usize * self.view_size,
                };
                self.device.CreateShaderResourceView(&resource, None, at);
                self.textures.insert(
                    id,
                    Texture {
                        resource,
                        size: image.size,
                        place,
                        filled: false,
                    },
                );
            }
            let Some(texture) = self.textures.get(&id) else {
                return Ok(false);
            };
            let pitch = (w * 4).next_multiple_of(256);
            let upload = buffer(&self.device, (pitch * h) as u64)?;
            let mut mapped = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut mapped))?;
            for y in 0..h {
                std::ptr::copy_nonoverlapping(
                    image.pixels.as_ptr().add(y * w * 4),
                    (mapped as *mut u8).add(y * pitch),
                    w * 4,
                );
            }
            upload.Unmap(0, None);
            if texture.filled {
                self.list.ResourceBarrier(&[barrier(
                    &texture.resource,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&upload),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: w as u32,
                            Height: h as u32,
                            Depth: 1,
                            RowPitch: pitch as u32,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&texture.resource),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            self.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            self.list.ResourceBarrier(&[barrier(
                &texture.resource,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            )]);
            self.slots[slot].sent.push(upload);
            Ok(true)
        }
    }
}

/// The command list being recorded, closed when dropped unless taken out.
struct Recording(Option<ID3D12GraphicsCommandList>);

impl Drop for Recording {
    fn drop(&mut self) {
        if let Some(list) = self.0.take() {
            // SAFETY: our own list, open; nothing of it is sent.
            let _ = unsafe { list.Close() };
        }
    }
}

/// `bytes` in a buffer of the slot's, grown when too small.
unsafe fn fill(
    device: &ID3D12Device,
    held: &mut Option<(ID3D12Resource, u64)>,
    bytes: &[u8],
) -> windows_core::Result<ID3D12Resource> {
    let need = bytes.len().max(1) as u64;
    if held.as_ref().is_none_or(|b| b.1 < need) {
        let size = need.next_power_of_two().max(64 * 1024);
        *held = Some((buffer(device, size)?, size));
    }
    let Some((resource, _)) = held.clone() else {
        return Err(windows_core::Error::from_hresult(HRESULT(-1)));
    };
    // SAFETY: a buffer of at least `bytes.len()` bytes, mapped for writing.
    unsafe {
        let mut mapped = std::ptr::null_mut();
        resource.Map(0, None, Some(&mut mapped))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped as *mut u8, bytes.len());
        resource.Unmap(0, None);
    }
    Ok(resource)
}

/// Draws the interface handed over into the frame `chain` is presenting.
pub unsafe fn frame(chain: *mut c_void) -> Result<(), String> {
    let text = |e: windows_core::Error| e.to_string();
    // SAFETY: the chain presenting now, its queue and objects of our own.
    unsafe {
        let Some(unknown) = IUnknown::from_raw_borrowed(&chain) else {
            return Ok(());
        };
        let swap_chain: IDXGISwapChain3 = unknown.cast().map_err(text)?;
        let back: ID3D12Resource = swap_chain
            .GetBuffer(swap_chain.GetCurrentBackBufferIndex())
            .map_err(text)?;
        let desc = back.GetDesc();
        let (width, height, format) = (desc.Width as u32, desc.Height, desc.Format);
        crate::WIDTH.store(width, Ordering::Relaxed);
        crate::HEIGHT.store(height, Ordering::Relaxed);
        if let Ok(window) = swap_chain.GetHwnd() {
            crate::WINDOW.store(window.0 as usize, Ordering::Relaxed);
        }
        if !crate::SHOWN.load(Ordering::Acquire) {
            return Ok(());
        }
        let (primitives, points, deltas) = {
            let mut pending = crate::PENDING.lock().unwrap_or_else(|e| e.into_inner());
            let Some(p) = pending.as_mut() else {
                return Ok(());
            };
            (
                p.primitives.clone(),
                p.pixels_per_point,
                std::mem::take(&mut p.textures),
            )
        };

        let mut held = PAINTER.lock().unwrap_or_else(|e| e.into_inner());
        let painter = held.get_or_insert_with(Painter::default);
        for delta in deltas {
            apply(&mut painter.images, &mut painter.changed, &delta);
        }
        if primitives.is_empty() {
            return Ok(());
        }
        // Said as a failure, so the menus without egui take over.
        let Some(queue) = hook::queue_of(&swap_chain) else {
            if hook::none_seen_yet() {
                return Ok(());
            }
            return Err("the queue this swap chain presents with is not known".into());
        };
        if painter
            .gpu
            .as_ref()
            .is_none_or(|g| g.queue != queue.as_raw() as usize || g.format != format)
        {
            if let Some(old) = painter.gpu.take() {
                old.wait(old.signalled);
            }
            painter.gpu = Some(Gpu::new(&queue, format)?);
            // A new device has none of the textures.
            painter.changed = painter.images.keys().copied().collect();
        }
        let Painter {
            gpu,
            images,
            changed,
        } = painter;
        let Some(g) = gpu.as_mut() else { return Ok(()) };

        g.next += 1;
        let index = g.next as usize % SLOTS;
        g.wait(g.slots[index].done);
        g.slots[index].sent.clear();
        let freed = std::mem::take(&mut g.slots[index].freed);
        g.free.extend(freed);
        g.slots[index].allocator.Reset().map_err(text)?;
        g.list
            .Reset(&g.slots[index].allocator, None)
            .map_err(text)?;
        // Closed again if this frame fails before it is sent, so the next
        // frame's reset finds it closed.
        let mut open = Recording(Some(g.list.clone()));

        // A texture not sent for want of a free view is tried again next
        // frame; all of them, if this frame fails before it is on the queue.
        let sent = send_changes(changed, |id| match images.get(&id) {
            Some(image) => g.send(index, id, image),
            None => {
                if let Some(old) = g.textures.remove(&id) {
                    g.slots[index].sent.push(old.resource);
                    g.slots[index].freed.push(old.place);
                }
                Ok(true)
            }
        })
        .map_err(text)?;

        // Every mesh in one vertex and one index buffer.
        let (mut vertices, mut indices) = (Vec::<Vertex>::new(), Vec::<u32>::new());
        let mut draws = Vec::new();
        for clipped in primitives.iter() {
            let Primitive::Mesh(mesh) = &clipped.primitive else {
                continue;
            };
            if mesh.indices.is_empty() {
                continue;
            }
            draws.push((
                clipped.clip_rect,
                mesh.texture_id,
                indices.len() as u32,
                mesh.indices.len() as u32,
                vertices.len() as i32,
            ));
            vertices.extend_from_slice(&mesh.vertices);
            indices.extend_from_slice(&mesh.indices);
        }
        let stride = std::mem::size_of::<Vertex>();
        let vertex_bytes =
            std::slice::from_raw_parts(vertices.as_ptr().cast::<u8>(), vertices.len() * stride);
        let index_bytes =
            std::slice::from_raw_parts(indices.as_ptr().cast::<u8>(), indices.len() * 4);
        let vertex_buffer =
            fill(&g.device, &mut g.slots[index].vertices, vertex_bytes).map_err(text)?;
        let index_buffer =
            fill(&g.device, &mut g.slots[index].indices, index_bytes).map_err(text)?;

        let target = g.targets.GetCPUDescriptorHandleForHeapStart();
        let view = D3D12_RENDER_TARGET_VIEW_DESC {
            Format: plain(format),
            ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        g.device.CreateRenderTargetView(&back, Some(&view), target);
        g.list.ResourceBarrier(&[barrier(
            &back,
            D3D12_RESOURCE_STATE_PRESENT,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        )]);
        g.list.OMSetRenderTargets(1, Some(&target), false, None);
        g.list.RSSetViewports(&[D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]);
        g.list.SetGraphicsRootSignature(&g.root);
        g.list.SetPipelineState(&g.pipeline);
        g.list.SetDescriptorHeaps(&[Some(g.views.clone())]);
        let (linear, scale) = colours(format);
        let constants = [width as f32 / points, height as f32 / points, linear, scale];
        g.list
            .SetGraphicsRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
        g.list
            .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        g.list.IASetVertexBuffers(
            0,
            Some(&[D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: vertex_buffer.GetGPUVirtualAddress(),
                SizeInBytes: vertex_bytes.len() as u32,
                StrideInBytes: stride as u32,
            }]),
        );
        g.list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: index_buffer.GetGPUVirtualAddress(),
            SizeInBytes: index_bytes.len() as u32,
            Format: DXGI_FORMAT_R32_UINT,
        }));
        let start = g.views.GetGPUDescriptorHandleForHeapStart().ptr;
        for (clip, id, first, count, base) in draws {
            let Some(texture) = g
                .textures
                .get(&id)
                .filter(|t| t.filled || sent.contains(&id))
            else {
                continue;
            };
            let rect = RECT {
                left: ((clip.min.x * points).round() as i32).clamp(0, width as i32),
                top: ((clip.min.y * points).round() as i32).clamp(0, height as i32),
                right: ((clip.max.x * points).round() as i32).clamp(0, width as i32),
                bottom: ((clip.max.y * points).round() as i32).clamp(0, height as i32),
            };
            if rect.right <= rect.left || rect.bottom <= rect.top {
                continue;
            }
            g.list.RSSetScissorRects(&[rect]);
            g.list.SetGraphicsRootDescriptorTable(
                1,
                D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: start + (texture.place as usize * g.view_size) as u64,
                },
            );
            g.list.DrawIndexedInstanced(count, 1, first, base, 0);
        }
        g.list.ResourceBarrier(&[barrier(
            &back,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PRESENT,
        )]);
        open.0 = None;
        g.list.Close().map_err(text)?;
        let list = g.list.cast::<ID3D12CommandList>().map_err(text)?;
        queue.ExecuteCommandLists(&[Some(list)]);
        settle(changed, &sent);
        for id in &sent {
            if let Some(t) = g.textures.get_mut(id) {
                t.filled = true;
            }
        }
        if let Err(e) = queue.Signal(&g.fence, g.next) {
            // The commands are on the queue with no value to wait for: when
            // they are done cannot be known, so nothing they use (this slot's
            // allocator and buffers, the textures, the views) may be reset or
            // freed. The objects are let go of without being released and
            // made anew next frame, every texture sent again.
            if let Some(lost) = gpu.take() {
                std::mem::forget(lost);
            }
            *changed = images.keys().copied().collect();
            return Err(format!("frame not signalled: {e}"));
        }
        g.signalled = g.next;
        g.slots[index].done = g.next;
        crate::DRAWN.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: u64) -> HashSet<TextureId> {
        (0..n).map(TextureId::Managed).collect()
    }

    #[test]
    fn a_failed_upload_midway_keeps_every_change() {
        let mut changed = ids(3);
        let mut tried = 0;
        let result = send_changes(&changed, |_| {
            tried += 1;
            if tried == 2 {
                Err("upload failed")
            } else {
                Ok(true)
            }
        });
        assert_eq!(result, Err("upload failed"));
        assert_eq!(changed, ids(3), "nothing settled");
        // The next frame sends them all.
        let sent = send_changes(&changed, |_| Ok::<_, ()>(true)).unwrap();
        settle(&mut changed, &sent);
        assert!(changed.is_empty());
    }

    #[test]
    fn a_frame_failing_after_its_uploads_sends_them_again() {
        let mut changed = ids(2);
        let sent = send_changes(&changed, |_| Ok::<_, ()>(true)).unwrap();
        assert_eq!(sent.len(), 2);
        // The frame fails before it is on the queue: not settled.
        assert_eq!(changed, ids(2));
        let sent = send_changes(&changed, |_| Ok::<_, ()>(true)).unwrap();
        settle(&mut changed, &sent);
        assert!(changed.is_empty());
    }

    #[test]
    fn a_resize_without_a_free_view_waits_for_one() {
        let mut changed = ids(3);
        let full = TextureId::Managed(1);
        let sent = send_changes(&changed, |id| Ok::<_, ()>(id != full)).unwrap();
        settle(&mut changed, &sent);
        assert_eq!(changed, HashSet::from([full]), "kept for later");
        // Still none free: still kept.
        let sent = send_changes(&changed, |_| Ok::<_, ()>(false)).unwrap();
        settle(&mut changed, &sent);
        assert_eq!(changed, HashSet::from([full]));
        // One freed.
        let sent = send_changes(&changed, |_| Ok::<_, ()>(true)).unwrap();
        settle(&mut changed, &sent);
        assert!(changed.is_empty());
    }
}
