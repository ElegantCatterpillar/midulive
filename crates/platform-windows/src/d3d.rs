//! Direct3D 11 compositor: draws layers into a BGRA canvas on the GPU, then
//! converts it to NV12 there and reads the planes back.
//!
//! The shaders mirror the CPU compositor of the app pixel for pixel: nearest
//! sampling, the same YCbCr matrices and ranges, and the same rounded-box
//! shape, border and shadow. One device is shared by every compositor; its
//! immediate context is only used under a lock.

use crate::cv::formats::{
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_OneComponent8,
};
use crate::cv::{PixelBuffer, PixelBufferMut};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, PCSTR, s};

const SHADERS: &str = r#"
cbuffer Params : register(b0) {
    float4 bounds;   // x0 y0 x1 y1, target pixels
    float4 target;   // width height
    float4 rect;     // layer x y w h, target pixels
    float4 region;   // u0 v0 u1 v1
    float4 shape;    // center x y, half w h, canvas pixels
    float4 shape2;   // radius border, canvas -> target scale x y
    float4 tint;     // fill rgb, opacity
    float4 border;   // border rgb
    float4 shadow;   // blur strength
    int4 src;        // kind width height flags
};
Texture2D<float4> t0 : register(t0);
Texture2D<float4> t1 : register(t1);

static const int SHAPED = 1;
static const int SHADOW = 2;
static const int VIDEO_RANGE = 4;
static const int BT601 = 8;

float4 vs_quad(uint id : SV_VertexID) : SV_Position {
    float x = (id & 1) != 0 ? bounds.z : bounds.x;
    float y = (id & 2) != 0 ? bounds.w : bounds.y;
    return float4(x / target.x * 2 - 1, 1 - y / target.y * 2, 0, 1);
}

// Source pixel for the target pixel whose center is `c`.
int pick(float c, float start, float len, float a, float b, int size) {
    float t = saturate((c - start) / max(len, 1e-3));
    return min(int((a + t * (b - a)) * size), size - 1);
}

float q(float v) {
    return floor(clamp(v * 255 + 0.5, 0, 255)) / 255;
}

// Premultiplied color and alpha of the source.
float4 fetch(float2 c) {
    int kind = src.x;
    if (kind == 0) return float4(tint.rgb, 1);
    int2 i = int2(pick(c.x, rect.x, rect.z, region.x, region.z, src.y),
                  pick(c.y, rect.y, rect.w, region.y, region.w, src.z));
    float4 p = t0.Load(int3(i, 0));
    if (kind == 1) return float4(p.rgb, 1);
    if (kind == 2) return p;
    if (kind == 3) return float4(p.rrr, 1);
    float l = p.r * 255;
    float2 ch = t1.Load(int3(i / 2, 0)).rg * 255;
    float cb, cr;
    if ((src.w & VIDEO_RANGE) != 0) {
        l = (l - 16) / 219; cb = (ch.x - 128) / 224; cr = (ch.y - 128) / 224;
    } else {
        l = l / 255; cb = (ch.x - 128) / 255; cr = (ch.y - 128) / 255;
    }
    float4 k = (src.w & BT601) != 0 ? float4(1.402, 0.344136, 0.714136, 1.772)
                                     : float4(1.5748, 0.187324, 0.468124, 1.8556);
    return float4(q(l + k.x * cr), q(l - k.y * cb - k.z * cr), q(l + k.w * cb), 1);
}

float rounded_box(float2 p, float2 h, float r) {
    r = clamp(r, 0, min(h.x, h.y));
    float2 d = abs(p) - h + r;
    return length(max(d, 0)) + min(max(d.x, d.y), 0) - r;
}

float smooth(float e0, float e1, float x) {
    float t = saturate((x - e0) / (e1 - e0));
    return t * t * (3 - 2 * t);
}

float4 ps_quad(float4 pos : SV_Position) : SV_Target {
    float4 s = fetch(pos.xy);
    float3 rgb = s.rgb;
    float a = s.a;
    if ((src.w & SHAPED) != 0) {
        float d = rounded_box(pos.xy / shape2.zw - shape.xy, shape.zw, shape2.x);
        if ((src.w & SHADOW) != 0) {
            float cover = (1 - smooth(-shadow.x, shadow.x, d)) * shadow.y;
            rgb *= cover;
            a *= cover;
        } else if (shape2.y > 0) {
            float outer = saturate(0.5 - d);
            float inner = saturate(0.5 - (d + shape2.y));
            float ring = outer - inner;
            rgb = rgb * inner + border.rgb * ring;
            a = a * inner + ring;
        } else {
            float outer = saturate(0.5 - d);
            rgb *= outer;
            a *= outer;
        }
        if (a <= 0) discard;
    }
    return float4(rgb, a) * tint.a;
}

// Y, Cb, Cr in 0..255.
float3 ycbcr(float3 c) {
    float y, cb, cr;
    if ((src.w & BT601) != 0) {
        y = 0.299 * c.r + 0.587 * c.g + 0.114 * c.b;
        cb = (c.b - y) / 1.772; cr = (c.r - y) / 1.402;
    } else {
        y = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
        cb = (c.b - y) / 1.8556; cr = (c.r - y) / 1.5748;
    }
    if ((src.w & VIDEO_RANGE) != 0) return float3(16 + y * 219, 128 + cb * 224, 128 + cr * 224);
    return float3(y * 255, 128 + cb * 255, 128 + cr * 255);
}

float q8(float v) {
    return floor(clamp(v + 0.5, 0, 255)) / 255;
}

float4 ps_luma(float4 pos : SV_Position) : SV_Target {
    return q8(ycbcr(t0.Load(int3(int2(pos.xy), 0)).rgb).x);
}

// Interleaved CbCr at half resolution, averaging each 2x2 block.
float4 ps_chroma(float4 pos : SV_Position) : SV_Target {
    int2 base = int2(pos.xy) * 2;
    int2 last = int2(target.xy) - 1;
    float2 sum = 0;
    for (int i = 0; i < 4; i++) {
        int2 p = min(base + int2(i & 1, i >> 1), last);
        sum += ycbcr(t0.Load(int3(p, 0)).rgb).yz;
    }
    return float4(q8(sum.x / 4), q8(sum.y / 4), 0, 1);
}
"#;

const SHAPED: i32 = 1;
const SHADOW: i32 = 2;
const VIDEO_RANGE: i32 = 4;
const BT601: i32 = 8;

/// Constant buffer of every pass; mirrors `Params` in the shaders.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    bounds: [f32; 4],
    target: [f32; 4],
    rect: [f32; 4],
    region: [f32; 4],
    shape: [f32; 4],
    shape2: [f32; 4],
    tint: [f32; 4],
    border: [f32; 4],
    shadow: [f32; 4],
    src: [i32; 4],
}

/// How long `shared` waits before trying again to create a device.
const RETRY: Duration = Duration::from_secs(5);

struct Cache {
    gpu: Option<Arc<Gpu>>,
    tried: Option<Instant>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    gpu: None,
    tried: None,
});

/// The shared device, or `None` when Direct3D 11 is unavailable. A failed
/// creation is tried again at most every few seconds.
pub fn shared() -> Option<Arc<Gpu>> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(gpu) = &cache.gpu {
        return Some(gpu.clone());
    }
    if cache.tried.is_some_and(|t| t.elapsed() < RETRY) {
        return None;
    }
    cache.tried = Some(Instant::now());
    match Gpu::new() {
        Ok(gpu) => {
            let gpu = Arc::new(gpu);
            cache.gpu = Some(gpu.clone());
            Some(gpu)
        }
        Err(e) => {
            log::warn!("Direct3D 11 compositor unavailable, using the CPU: {e}");
            None
        }
    }
}

/// Forgets a device that stopped working (removed or reset), so the next
/// `shared` creates a new one. Holders of the old device keep their handle.
pub fn discard(gpu: &Arc<Gpu>) {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.gpu.as_ref().is_some_and(|g| Arc::ptr_eq(g, gpu)) {
        cache.gpu = None;
        cache.tried = None;
    }
}

pub struct Gpu {
    device: ID3D11Device,
    pipeline: Mutex<Pipeline>,
}

struct Pipeline {
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    quad: ID3D11PixelShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    over: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    params: ID3D11Buffer,
}

/// A BGRA frame kept on the GPU, such as a captured screen. Read by the
/// compositor without leaving the GPU; `read` copies it to CPU memory.
pub struct GpuImage {
    gpu: Arc<Gpu>,
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    size: (u32, u32),
}

// SAFETY: Direct3D 11 resources and views are free-threaded; the only
// immediate-context use (`read`) goes through the device's lock.
unsafe impl Send for GpuImage {}
// SAFETY: as above; the image is never mutated after creation except by GPU
// copies issued under the device's lock.
unsafe impl Sync for GpuImage {}

impl std::fmt::Debug for GpuImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuImage")
            .field("size", &self.size)
            .finish()
    }
}

impl GpuImage {
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Tight BGRA rows and their stride, copied from the GPU.
    pub(crate) fn read(&self) -> Option<(Vec<u8>, usize)> {
        self.gpu.read_image(self)
    }
}

/// Most textures a capture keeps for reuse.
const POOLED: usize = 4;

/// Textures that captured frames are copied into, reused once no frame
/// refers to them any more.
#[derive(Default)]
pub struct FramePool {
    images: Vec<Arc<GpuImage>>,
}

/// A source uploaded to the GPU.
pub struct Texture {
    views: [Option<ID3D11ShaderResourceView>; 2],
    kind: i32,
    width: u32,
    height: u32,
    flags: i32,
    /// A pooled frame drawn in place stays reserved while this lives.
    _frame: Option<Arc<GpuImage>>,
}

pub enum Fill<'a> {
    /// `0xRRGGBB`.
    Color(u32),
    Texture(&'a Texture),
}

/// Rounded box clipping a quad, in canvas pixels.
#[derive(Clone, Copy)]
pub struct Shape {
    pub center: (f32, f32),
    pub half: (f32, f32),
    pub radius: f32,
    pub border: f32,
    pub border_rgb: u32,
    /// Canvas pixels to target pixels.
    pub scale: (f32, f32),
    /// (blur, strength): draw the soft shadow of the box instead.
    pub shadow: Option<(f32, f32)>,
}

pub struct Quad<'a> {
    pub fill: Fill<'a>,
    /// Target pixels covered: x0, y0, x1, y1.
    pub bounds: [u32; 4],
    /// The layer in target pixels: x, y, w, h.
    pub rect: [f32; 4],
    /// Visible part of the source, normalized (u0, v0, u1, v1).
    pub region: [f32; 4],
    /// Opacity in 0..=1.
    pub opacity: f32,
    pub shape: Option<Shape>,
}

/// Render targets of one output size, reused between frames.
pub struct Targets {
    size: (u32, u32),
    canvas_rtv: ID3D11RenderTargetView,
    canvas_srv: ID3D11ShaderResourceView,
    luma: ID3D11Texture2D,
    luma_rtv: ID3D11RenderTargetView,
    chroma: ID3D11Texture2D,
    chroma_rtv: ID3D11RenderTargetView,
    luma_read: ID3D11Texture2D,
    chroma_read: ID3D11Texture2D,
}

fn err(e: windows::core::Error) -> String {
    e.message()
}

fn rgb(c: u32) -> [f32; 3] {
    [16, 8, 0].map(|shift| ((c >> shift) & 0xFF) as f32 / 255.0)
}

fn create_device(
    kind: D3D_DRIVER_TYPE,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    // SAFETY: out pointers are valid for the call.
    unsafe {
        D3D11CreateDevice(
            None,
            kind,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    match (device, context) {
        (Some(d), Some(c)) => Ok((d, c)),
        _ => Err(windows::core::Error::empty()),
    }
}

fn compile(entry: PCSTR, profile: PCSTR) -> Result<ID3DBlob, String> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: the source slice and out pointers are valid for the call.
    let result = unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            s!("compositor.hlsl"),
            None,
            None,
            entry,
            profile,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = result {
        let detail = errors.map(|b| String::from_utf8_lossy(blob(&b)).into_owned());
        return Err(detail.unwrap_or_else(|| e.message()));
    }
    code.ok_or_else(|| "no shader code".into())
}

fn blob(b: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns this many bytes for as long as it lives.
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast(), b.GetBufferSize()) }
}

impl Gpu {
    fn new() -> Result<Self, String> {
        let (device, context) = create_device(D3D_DRIVER_TYPE_HARDWARE)
            .or_else(|_| create_device(D3D_DRIVER_TYPE_WARP))
            .map_err(err)?;
        // Screen capture uses the device from its own threads.
        let multithread: ID3D11Multithread = context.cast().map_err(err)?;
        // SAFETY: plain setter on a live context.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let vs_code = compile(s!("vs_quad"), s!("vs_4_0"))?;
        let ps = |entry| -> Result<ID3D11PixelShader, String> {
            let code = compile(entry, s!("ps_4_0"))?;
            let mut shader = None;
            // SAFETY: valid bytecode and out pointer.
            unsafe { device.CreatePixelShader(blob(&code), None, Some(&mut shader)) }
                .map_err(err)?;
            shader.ok_or_else(|| "no pixel shader".into())
        };
        let (quad, luma, chroma) = (ps(s!("ps_quad"))?, ps(s!("ps_luma"))?, ps(s!("ps_chroma"))?);
        let mut vs = None;
        let target = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend = D3D11_BLEND_DESC::default();
        blend.RenderTarget[0] = target;
        let raster_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            ..Default::default()
        };
        let params_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<Params>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let (mut over, mut raster, mut params) = (None, None, None);
        // SAFETY: descriptors and out pointers are valid for each call.
        unsafe {
            device
                .CreateVertexShader(blob(&vs_code), None, Some(&mut vs))
                .map_err(err)?;
            device
                .CreateBlendState(&blend, Some(&mut over))
                .map_err(err)?;
            device
                .CreateRasterizerState(&raster_desc, Some(&mut raster))
                .map_err(err)?;
            device
                .CreateBuffer(&params_desc, None, Some(&mut params))
                .map_err(err)?;
        }
        let missing = || "Direct3D object not created".to_string();
        Ok(Self {
            device,
            pipeline: Mutex::new(Pipeline {
                context,
                vs: vs.ok_or_else(missing)?,
                quad,
                luma,
                chroma,
                over: over.ok_or_else(missing)?,
                raster: raster.ok_or_else(missing)?,
                params: params.ok_or_else(missing)?,
            }),
        })
    }

    fn texture(
        &self,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        usage: D3D11_USAGE,
        bind: D3D11_BIND_FLAG,
        cpu: D3D11_CPU_ACCESS_FLAG,
        data: Option<(&[u8], usize)>,
    ) -> Option<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: cpu.0 as u32,
            MiscFlags: 0,
        };
        let init = data.map(|(bytes, stride)| D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: stride as u32,
            SysMemSlicePitch: 0,
        });
        let mut texture = None;
        // SAFETY: `init` points into `data`, which outlives the call, and holds
        // `height` rows of `stride` bytes.
        unsafe {
            self.device.CreateTexture2D(
                &desc,
                init.as_ref().map(|i| i as *const _),
                Some(&mut texture),
            )
        }
        .inspect_err(|e| log::warn!("CreateTexture2D failed: {}", e.message()))
        .ok()?;
        texture
    }

    fn view(&self, texture: &ID3D11Texture2D) -> Option<ID3D11ShaderResourceView> {
        let mut view = None;
        // SAFETY: valid texture and out pointer.
        unsafe {
            self.device
                .CreateShaderResourceView(texture, None, Some(&mut view))
        }
        .ok()?;
        view
    }

    fn target_view(&self, texture: &ID3D11Texture2D) -> Option<ID3D11RenderTargetView> {
        let mut view = None;
        // SAFETY: valid texture and out pointer.
        unsafe {
            self.device
                .CreateRenderTargetView(texture, None, Some(&mut view))
        }
        .ok()?;
        view
    }

    fn source(
        &self,
        size: (u32, u32),
        format: DXGI_FORMAT,
        data: &[u8],
        stride: usize,
    ) -> Option<ID3D11ShaderResourceView> {
        let rows = size.1 as usize;
        let bytes = match format {
            DXGI_FORMAT_R8_UNORM => 1,
            DXGI_FORMAT_R8G8_UNORM => 2,
            _ => 4,
        };
        // Direct3D reads `rows - 1` strides plus one full last row.
        let row = size.0 as usize * bytes;
        if row == 0 || rows == 0 || stride < row || data.len() < stride * (rows - 1) + row {
            return None;
        }
        let texture = self.texture(
            size,
            format,
            D3D11_USAGE_IMMUTABLE,
            D3D11_BIND_SHADER_RESOURCE,
            D3D11_CPU_ACCESS_FLAG(0),
            Some((data, stride)),
        )?;
        self.view(&texture)
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Copies the top-left `size` of `source`, a BGRA texture of this device,
    /// into a pooled texture and wraps it as a frame.
    pub fn copy_frame(
        self: &Arc<Self>,
        source: &ID3D11Texture2D,
        size: (u32, u32),
        pool: &mut FramePool,
    ) -> Option<PixelBuffer> {
        pool.images
            .retain(|i| i.size == size && Arc::ptr_eq(&i.gpu, self));
        // Only the pool refers to an image no frame holds any more.
        let image = match pool.images.iter().find(|i| Arc::strong_count(i) == 1) {
            Some(image) => image.clone(),
            None => {
                let texture = self.texture(
                    size,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_USAGE_DEFAULT,
                    D3D11_BIND_SHADER_RESOURCE,
                    D3D11_CPU_ACCESS_FLAG(0),
                    None,
                )?;
                let image = Arc::new(GpuImage {
                    gpu: self.clone(),
                    view: self.view(&texture)?,
                    texture,
                    size,
                });
                if pool.images.len() < POOLED {
                    pool.images.push(image.clone());
                }
                image
            }
        };
        let area = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: size.0,
            bottom: size.1,
            back: 1,
        };
        let p = self.pipeline.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: both textures belong to this device, are BGRA and hold at
        // least `size`; the context is used under the lock.
        unsafe {
            p.context
                .CopySubresourceRegion(&image.texture, 0, 0, 0, 0, source, 0, Some(&area));
        }
        Some(PixelBuffer::from_gpu(image))
    }

    fn read_image(&self, image: &GpuImage) -> Option<(Vec<u8>, usize)> {
        let staging = self.texture(
            image.size,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_USAGE_STAGING,
            D3D11_BIND_FLAG(0),
            D3D11_CPU_ACCESS_READ,
            None,
        )?;
        let (width, height) = (image.size.0 as usize, image.size.1 as usize);
        let row = width * 4;
        let mut data = vec![0; row * height];
        let p = self.pipeline.lock().unwrap_or_else(|e| e.into_inner());
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures belong to this device with the same size and
        // format; the mapping holds `height` rows of `RowPitch` bytes and is
        // released before the lock.
        unsafe {
            p.context.CopyResource(&staging, &image.texture);
            p.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .inspect_err(|e| log::warn!("Reading a GPU frame failed: {}", e.message()))
                .ok()?;
            for (y, dst) in data.chunks_exact_mut(row).enumerate() {
                let src = std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                    row,
                );
                dst.copy_from_slice(src);
            }
            p.context.Unmap(&staging, 0);
        }
        Some((data, row))
    }

    /// Uploads a frame of any format the app produces. A frame already on
    /// this device is used in place.
    #[allow(non_upper_case_globals)]
    pub fn upload_frame(&self, frame: &PixelBuffer) -> Option<Texture> {
        if let Some(image) = frame.gpu_image()
            && std::ptr::eq(Arc::as_ptr(&image.gpu), self)
        {
            return Some(Texture {
                views: [Some(image.view.clone()), None],
                kind: 1,
                width: image.size.0,
                height: image.size.1,
                flags: 0,
                _frame: Some(image.clone()),
            });
        }
        let lock = frame.lock_read()?;
        let p0 = lock.plane(0)?;
        let size = (p0.width as u32, p0.height as u32);
        let format = frame.pixel_format();
        let (kind, views, flags) = match format {
            kCVPixelFormatType_32BGRA => (
                1,
                [
                    Some(self.source(size, DXGI_FORMAT_B8G8R8A8_UNORM, p0.data, p0.stride)?),
                    None,
                ],
                0,
            ),
            kCVPixelFormatType_OneComponent8 => (
                3,
                [
                    Some(self.source(size, DXGI_FORMAT_R8_UNORM, p0.data, p0.stride)?),
                    None,
                ],
                0,
            ),
            _ => {
                let p1 = lock.plane(1)?;
                let luma = self.source(size, DXGI_FORMAT_R8_UNORM, p0.data, p0.stride)?;
                let chroma = self.source(
                    (p1.width as u32, p1.height as u32),
                    DXGI_FORMAT_R8G8_UNORM,
                    p1.data,
                    p1.stride,
                )?;
                let mut flags = 0;
                if format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange {
                    flags |= VIDEO_RANGE;
                }
                if frame.is_bt601() {
                    flags |= BT601;
                }
                (4, [Some(luma), Some(chroma)], flags)
            }
        };
        Some(Texture {
            views,
            kind,
            width: size.0,
            height: size.1,
            flags,
            _frame: None,
        })
    }

    /// Uploads premultiplied BGRA, `width * 4` bytes per row.
    pub fn upload_premultiplied(
        &self,
        width: usize,
        height: usize,
        data: &[u8],
    ) -> Option<Texture> {
        let view = self.source(
            (width as u32, height as u32),
            DXGI_FORMAT_B8G8R8A8_UNORM,
            data,
            width * 4,
        )?;
        Some(Texture {
            views: [Some(view), None],
            kind: 2,
            width: width as u32,
            height: height as u32,
            flags: 0,
            _frame: None,
        })
    }

    fn targets(&self, size: (u32, u32)) -> Option<Targets> {
        let rt = D3D11_BIND_FLAG(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0);
        let half = (size.0 / 2, size.1 / 2);
        let none = D3D11_CPU_ACCESS_FLAG(0);
        let canvas = self.texture(
            size,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_USAGE_DEFAULT,
            rt,
            none,
            None,
        )?;
        let luma = self.texture(
            size,
            DXGI_FORMAT_R8_UNORM,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_RENDER_TARGET,
            none,
            None,
        )?;
        let chroma = self.texture(
            half,
            DXGI_FORMAT_R8G8_UNORM,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_RENDER_TARGET,
            none,
            None,
        )?;
        let read = |size, format| {
            self.texture(
                size,
                format,
                D3D11_USAGE_STAGING,
                D3D11_BIND_FLAG(0),
                D3D11_CPU_ACCESS_READ,
                None,
            )
        };
        Some(Targets {
            size,
            canvas_rtv: self.target_view(&canvas)?,
            canvas_srv: self.view(&canvas)?,
            luma_rtv: self.target_view(&luma)?,
            chroma_rtv: self.target_view(&chroma)?,
            luma_read: read(size, DXGI_FORMAT_R8_UNORM)?,
            chroma_read: read(half, DXGI_FORMAT_R8G8_UNORM)?,
            luma,
            chroma,
        })
    }

    /// Clears the canvas to `background`, draws `quads` in order, and writes
    /// the result to `out` (NV12, even size) with its matrix and range.
    pub fn render(
        &self,
        targets: &mut Option<Targets>,
        background: u32,
        quads: &[Quad],
        out: &mut PixelBufferMut,
        bt601: bool,
        video_range: bool,
    ) -> Option<()> {
        let size = (out.width() as u32, out.height() as u32);
        if size.0 < 2 || size.1 < 2 || size.0 % 2 != 0 || size.1 % 2 != 0 {
            return None;
        }
        if targets.as_ref().is_none_or(|t| t.size != size) {
            *targets = self.targets(size);
        }
        let t = targets.as_ref()?;
        let p = self.pipeline.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = &p.context;
        let target = [size.0 as f32, size.1 as f32, 0.0, 0.0];
        let mut flags = 0;
        if bt601 {
            flags |= BT601;
        }
        if video_range {
            flags |= VIDEO_RANGE;
        }
        // SAFETY: every resource bound below was created on this device and
        // lives until the end of the call; the context is used under the lock.
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&p.vs, None);
            ctx.RSSetState(&p.raster);
            ctx.VSSetConstantBuffers(0, Some(&[Some(p.params.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(p.params.clone())]));
            let viewport = |(w, h): (u32, u32)| D3D11_VIEWPORT {
                Width: w as f32,
                Height: h as f32,
                MaxDepth: 1.0,
                ..Default::default()
            };

            // Layers.
            ctx.OMSetRenderTargets(Some(&[Some(t.canvas_rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[viewport(size)]));
            let [r, g, b] = rgb(background);
            ctx.ClearRenderTargetView(&t.canvas_rtv, &[r, g, b, 1.0]);
            ctx.OMSetBlendState(&p.over, None, u32::MAX);
            ctx.PSSetShader(&p.quad, None);
            for quad in quads {
                let [x0, y0, x1, y1] = quad.bounds;
                if x0 >= x1.min(size.0) || y0 >= y1.min(size.1) || quad.opacity <= 0.0 {
                    continue;
                }
                let mut params = Params {
                    bounds: [
                        x0 as f32,
                        y0 as f32,
                        x1.min(size.0) as f32,
                        y1.min(size.1) as f32,
                    ],
                    target,
                    rect: quad.rect,
                    region: quad.region,
                    tint: [0.0, 0.0, 0.0, quad.opacity],
                    ..Default::default()
                };
                match quad.fill {
                    Fill::Color(c) => {
                        let [r, g, b] = rgb(c);
                        params.tint[..3].copy_from_slice(&[r, g, b]);
                        ctx.PSSetShaderResources(0, Some(&[None, None]));
                    }
                    Fill::Texture(tex) => {
                        params.src = [tex.kind, tex.width as i32, tex.height as i32, tex.flags];
                        ctx.PSSetShaderResources(0, Some(&tex.views));
                    }
                }
                if let Some(s) = quad.shape {
                    params.shape = [s.center.0, s.center.1, s.half.0, s.half.1];
                    params.shape2 = [s.radius, s.border, s.scale.0, s.scale.1];
                    let [r, g, b] = rgb(s.border_rgb);
                    params.border = [r, g, b, 0.0];
                    params.src[3] |= SHAPED;
                    if let Some((blur, strength)) = s.shadow {
                        params.shadow = [blur, strength, 0.0, 0.0];
                        params.src[3] |= SHADOW;
                    }
                }
                ctx.UpdateSubresource(&p.params, 0, None, (&raw const params).cast(), 0, 0);
                ctx.Draw(4, 0);
            }

            // NV12.
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[Some(t.canvas_srv.clone()), None]));
            // Both passes cover their whole target; `target` keeps the canvas
            // size so the chroma pass knows where the canvas ends.
            let params = Params {
                bounds: [0.0, 0.0, target[0], target[1]],
                target,
                src: [0, 0, 0, flags],
                ..Default::default()
            };
            ctx.UpdateSubresource(&p.params, 0, None, (&raw const params).cast(), 0, 0);
            for (rtv, shader, area) in [
                (&t.luma_rtv, &p.luma, size),
                (&t.chroma_rtv, &p.chroma, (size.0 / 2, size.1 / 2)),
            ] {
                ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                ctx.RSSetViewports(Some(&[viewport(area)]));
                ctx.PSSetShader(shader, None);
                ctx.Draw(4, 0);
            }
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None, None]));
            ctx.CopyResource(&t.luma_read, &t.luma);
            ctx.CopyResource(&t.chroma_read, &t.chroma);

            let mut lock = out.lock()?;
            for (index, staging, bytes, scale) in
                [(0, &t.luma_read, 1, 1), (1, &t.chroma_read, 2, 2)]
            {
                let plane = lock.plane_mut(index)?;
                // The staging texture is exactly this size; never read past it.
                let expected = (size.0 / scale, size.1 / scale);
                if (plane.width as u32, plane.height as u32) != expected {
                    return None;
                }
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .inspect_err(|e| log::warn!("Map failed: {}", e.message()))
                    .ok()?;
                let row = plane.width * bytes;
                for y in 0..plane.height {
                    let src = std::slice::from_raw_parts(
                        mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                        row,
                    );
                    plane.data[y * plane.stride..][..row].copy_from_slice(src);
                }
                ctx.Unmap(staging, 0);
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::ColorMatrix;
    use crate::cv::formats::kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;

    fn nv12(w: u32, h: u32, full: bool) -> PixelBufferMut {
        let fmt = if full {
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        };
        PixelBufferMut::new(w, h, fmt, ColorMatrix::Bt709).unwrap()
    }

    #[test]
    fn background_and_quad_reach_the_planes() {
        let gpu = shared().expect("Direct3D 11 or WARP");
        let mut out = nv12(8, 4, false);
        let quad = Quad {
            fill: Fill::Color(0xFFFFFF),
            bounds: [4, 0, 8, 4],
            rect: [4.0, 0.0, 4.0, 4.0],
            region: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            shape: None,
        };
        let mut targets = None;
        gpu.render(&mut targets, 0x000000, &[quad], &mut out, false, true)
            .unwrap();
        let mut lock = out.lock().unwrap();
        let luma = lock.plane_mut(0).unwrap();
        assert_eq!(luma.data[0], 16);
        assert_eq!(luma.data[7], 235);
        let chroma = lock.plane_mut(1).unwrap();
        assert!(chroma.data[..4].iter().all(|&c| c == 128));
    }

    #[test]
    fn discarded_devices_are_replaced() {
        let first = shared().expect("Direct3D 11 or WARP");
        discard(&first);
        let second = shared().expect("a new device");
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(
            Arc::ptr_eq(&second, &shared().unwrap()),
            "the new device is kept"
        );
    }

    #[test]
    fn short_uploads_are_refused() {
        let gpu = shared().expect("Direct3D 11 or WARP");
        assert!(gpu.upload_premultiplied(4, 2, &[0; 31]).is_none());
        assert!(gpu.upload_premultiplied(4, 2, &[0; 32]).is_some());
    }

    /// An 8x6 BGRA texture whose bytes count up from 0.
    fn counting_texture(gpu: &Gpu) -> (ID3D11Texture2D, Vec<u8>) {
        let pixels: Vec<u8> = (0..8 * 6 * 4).map(|i| (i % 251) as u8).collect();
        let texture = gpu
            .texture(
                (8, 6),
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_USAGE_DEFAULT,
                D3D11_BIND_SHADER_RESOURCE,
                D3D11_CPU_ACCESS_FLAG(0),
                Some((&pixels, 32)),
            )
            .unwrap();
        (texture, pixels)
    }

    #[test]
    fn copied_frames_stay_on_the_gpu_and_read_back() {
        let gpu = shared().expect("Direct3D 11 or WARP");
        let (source, pixels) = counting_texture(&gpu);
        let mut pool = FramePool::default();
        let frame = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        assert!(frame.gpu_image().is_some());
        assert!(!frame.has_cpu_copy(), "no readback until someone reads");
        assert_eq!((frame.width(), frame.height()), (6, 4));
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        assert_eq!((plane.width, plane.height), (6, 4));
        for y in 0..4 {
            assert_eq!(plane.row(y, 24), &pixels[y * 32..y * 32 + 24], "row {y}");
        }
    }

    #[test]
    fn pooled_textures_are_reused_once_released() {
        let gpu = shared().expect("Direct3D 11 or WARP");
        let (source, _) = counting_texture(&gpu);
        let mut pool = FramePool::default();
        let raw = |f: &PixelBuffer| f.gpu_image().unwrap().texture.as_raw();
        let first = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        let held = raw(&first);
        let second = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        assert_ne!(raw(&second), held, "a texture in use is not overwritten");
        drop(first);
        let third = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        assert_eq!(raw(&third), held, "a released texture is reused");
    }

    #[test]
    fn a_drawn_texture_keeps_its_pooled_frame() {
        let gpu = shared().expect("Direct3D 11 or WARP");
        let (source, _) = counting_texture(&gpu);
        let mut pool = FramePool::default();
        let raw = |f: &PixelBuffer| f.gpu_image().unwrap().texture.as_raw();
        let first = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        let held = raw(&first);
        let texture = gpu.upload_frame(&first).unwrap();
        drop(first);
        let second = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        assert_ne!(
            raw(&second),
            held,
            "a texture still drawn is not overwritten"
        );
        drop(texture);
    }

    #[test]
    fn gpu_frames_render_like_cpu_frames() {
        let gpu = shared().expect("Direct3D 11 or WARP");
        let (source, _) = counting_texture(&gpu);
        let mut pool = FramePool::default();
        let on_gpu = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        let mut copy =
            PixelBufferMut::new(6, 4, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709).unwrap();
        {
            let read = on_gpu.lock_read().unwrap();
            let src = read.plane(0).unwrap();
            let mut lock = copy.lock().unwrap();
            let dst = lock.plane_mut(0).unwrap();
            for y in 0..4 {
                dst.data[y * dst.stride..][..24].copy_from_slice(src.row(y, 24));
            }
        }
        let on_cpu = copy.into_shared();
        let draw = |frame: &PixelBuffer| {
            let texture = gpu.upload_frame(frame).unwrap();
            let quad = Quad {
                fill: Fill::Texture(&texture),
                bounds: [0, 0, 6, 4],
                rect: [0.0, 0.0, 6.0, 4.0],
                region: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                shape: None,
            };
            let mut out = nv12(6, 4, true);
            gpu.render(&mut None, 0, &[quad], &mut out, false, true)
                .unwrap();
            let mut lock = out.lock().unwrap();
            let planes = (
                lock.plane_mut(0).unwrap().data.to_vec(),
                lock.plane_mut(1).unwrap().data.to_vec(),
            );
            planes
        };
        let fresh = gpu.copy_frame(&source, (6, 4), &mut pool).unwrap();
        assert_eq!(draw(&fresh), draw(&on_cpu));
        assert!(
            !fresh.has_cpu_copy(),
            "the GPU frame was drawn without a readback"
        );
    }

    #[test]
    fn odd_sizes_are_refused() {
        let gpu = shared().expect("Direct3D 11 or WARP");
        let mut targets = None;
        let mut out = nv12(7, 4, false);
        assert!(
            gpu.render(&mut targets, 0, &[], &mut out, false, true)
                .is_none()
        );
        let mut out = nv12(8, 3, false);
        assert!(
            gpu.render(&mut targets, 0, &[], &mut out, false, true)
                .is_none()
        );
    }
}
