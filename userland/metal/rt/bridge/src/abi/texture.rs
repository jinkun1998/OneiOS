// SPDX-License-Identifier: MIT
//! Textures: rt's textures at the bridge's indices (given back through the retire gate), over buffers and surface planes, in
//! heaps, and views. Memoryless storage is a Private texture (rt builds none: Gap::MemorylessTexture). What rt keeps no
//! getter of (the options word, rotation, framebufferOnly, isDrawable, the purgeable state) the handle keeps.

use super::device::{device_of, DeviceRef, NmbDevice};
use super::memory::{next_root_key, purgeable, MemoryKey, NmbBuffer, NmbHeap};
use super::{boxed, e, get, get_mut, guard, raw, release, words, Options};
use metal2vulkan_runtime as rt;
use rt::{TextureSwizzle, TextureSwizzleChannels, TextureType, TextureUsage};
use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

#[repr(C)]
pub struct NmbTextureDescriptor {
    pub kind: u64,
    pub format: u64,
    pub width: u64,
    pub height: u64,
    pub depth: u64,
    pub levels: u64,
    pub samples: u64,
    pub array_length: u64,
    pub usage: u64,
    pub options: u64,
    pub rotation: u64,
    pub framebuffer_only: u64,
    pub is_drawable: u64,
}

pub struct NmbTexture {
    pub(crate) texture: rt::Texture,
    /// Underlying memory identity (`Root`, `Host`/IOSurface range, or `Block` range), inherited across views and over-buffer textures.
    pub(crate) key: MemoryKey,
    /// The Metal pixel format asked for (0: the texture's own): rt holds some of Apple's in another (`super::stored`), and
    /// `nmb_texture_describe` answers this one.
    asked: u64,
    /// An extended-range texture over a buffer (`over_buffer_xr`): the buffer whose bytes are Apple's, where the CPU's
    /// `replaceRegion` and `getBytes` take and read them.
    xr_over: Option<XrOver>,
    pub(crate) device: DeviceRef,
    index: Option<u32>,
    options: u64,
    rotation: u64,
    framebuffer_only: bool,
    is_drawable: bool,
    purgeable: AtomicU64,
    /// A heap texture's heap and range, given back through the gate (automatic heaps).
    heap: Option<(Arc<super::memory::HeapInner>, Option<(u64, u64)>)>,
}

/// Where an extended-range texture over a buffer keeps Apple's bytes: its colour plane.
#[derive(Clone)]
struct XrOver {
    buffer: rt::Buffer,
    offset: u64,
    bytes_per_row: u64,
}

impl Drop for NmbTexture {
    fn drop(&mut self) {
        let d = device_of(self.device);
        if let Some(index) = self.index.take() {
            let indices = d.indices.clone();
            d.gate.after_retire(move || indices.give(rt::IndexClass::Texture, index));
        }
        if let Some((heap, Some(range))) = self.heap.take() {
            d.gate.after_retire(move || heap.free(range));
        }
    }
}

fn u32_of(v: u64, what: &str) -> Result<u32, String> {
    u32::try_from(v).map_err(|_| format!("{what} {v} is past 32 bits"))
}

fn swizzle_channels(swizzle: u32) -> Result<TextureSwizzleChannels, String> {
    if swizzle == 0 {
        return Ok(TextureSwizzleChannels::DEFAULT);
    }
    let ch = |shift: u32| raw::<TextureSwizzle>(((swizzle >> shift) & 0xff) as u64, "texture swizzle");
    Ok(TextureSwizzleChannels { red: ch(0)?, green: ch(8)?, blue: ch(16)?, alpha: ch(24)? })
}

fn descriptor(
    d: *const NmbTextureDescriptor,
    swizzle: u32,
) -> Result<(rt::TextureDescriptor, &'static NmbTextureDescriptor), String> {
    let d: &'static NmbTextureDescriptor = get(d)?;
    let mut out = rt::TextureDescriptor::new(
        raw::<TextureType>(d.kind, "texture type")?,
        super::pixel_format(d.format, "pixel format")?,
        u32_of(d.width, "width")?,
        u32_of(d.height.max(1), "height")?,
    );
    out.depth = u32_of(d.depth.max(1), "depth")?;
    out.mipmap_level_count = u32_of(d.levels.max(1), "levels")?;
    out.sample_count = u32_of(d.samples.max(1), "samples")?;
    out.array_length = u32_of(d.array_length.max(1), "array length")?;
    out.usage = raw::<TextureUsage>(d.usage, "texture usage")?;
    out.storage_mode = Options(d.options).storage_mode();
    out.swizzle = swizzle_channels(swizzle)?;
    Ok((out, d))
}

/// Whether a shader may reach a texture of `pf` and `usage`, matching `metal2vulkan_runtime`'s `reached`: read or write, a
/// colour render target (a fragment function reads it through its attachment; depth/stencil targets without read/write take no
/// index), or Unknown (0), which Metal expands to every usage including read/write.
fn reached(pf: rt::PixelFormat, usage: TextureUsage) -> bool {
    usage.as_raw() == 0
        || usage.intersects(TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE)
        || (usage.contains(TextureUsage::RENDER_TARGET) && !metal2vulkan::metal::format::is_depth_stencil(pf))
}

impl NmbTexture {
    fn new(
        texture: rt::Texture,
        d: &NmbDevice,
        index: Option<u32>,
        source: &NmbTextureDescriptor,
        key: MemoryKey,
    ) -> NmbTexture {
        NmbTexture {
            texture,
            key,
            asked: source.format,
            xr_over: None,
            device: d as *const NmbDevice,
            index,
            options: source.options,
            rotation: source.rotation,
            framebuffer_only: source.framebuffer_only != 0,
            is_drawable: source.is_drawable != 0,
            purgeable: AtomicU64::new(2),
            heap: None,
        }
    }
}

/// Makes a texture at a new index where a shader may reach it; the index goes back where the make fails.
fn at_index(
    d: &NmbDevice,
    pf: rt::PixelFormat,
    usage: TextureUsage,
    make: impl FnOnce(Option<u32>) -> Result<rt::Texture, rt::Error>,
) -> Result<(rt::Texture, Option<u32>), String> {
    let index = if reached(pf, usage) {
        Some(d.indices.take(rt::IndexClass::Texture).ok_or("no texture index is free")?)
    } else {
        None
    };
    match make(index) {
        Ok(t) => Ok((t, index)),
        Err(why) => {
            if let Some(i) = index {
                d.indices.give(rt::IndexClass::Texture, i);
            }
            Err(format!("{why}"))
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_swizzle(
    device: *mut NmbDevice,
    descriptor_: *const NmbTextureDescriptor,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        let d = get(device)?;
        let (desc, source) = descriptor(descriptor_, swizzle)?;
        let (t, index) = at_index(d, desc.pixel_format, desc.usage, |i| d.device.new_texture(&desc, i))
            .map_err(|w| format!("texture: {w}"))?;
        Ok(boxed(NmbTexture::new(t, d, index, source, next_root_key())))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new(device: *mut NmbDevice, descriptor_: *const NmbTextureDescriptor) -> *mut NmbTexture {
    nmb_texture_new_swizzle(device, descriptor_, 0)
}

fn over_buffer(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    swizzle: u32,
) -> Result<*mut NmbTexture, String> {
    let asked = raw::<rt::PixelFormat>(get(descriptor_)?.format, "pixel format")?;
    if rt::XrEncoding::of(asked).is_some() {
        return over_buffer_xr(buffer, descriptor_, asked, offset, bytes_per_row, None, swizzle);
    }
    let b = get(buffer)?;
    let d = device_of(b.device);
    let (desc, source) = descriptor(descriptor_, swizzle)?;
    let (t, index) =
        at_index(d, desc.pixel_format, desc.usage, |i| b.buffer.new_texture(&desc, i, offset, bytes_per_row))
            .map_err(|w| format!("texture over a buffer: {w}"))?;
    Ok(boxed(NmbTexture::new(t, d, index, source, b.key)))
}

/// One of Apple's extended-range forms over a buffer or a surface (`BGR10_XR`, `BGRA10_XR`, the two-plane
/// `RGB10A8_2P_XR10` with its alpha plane in `planes`, and their `_sRGB` twins): rt patch 0012's texture
/// (`Buffer::new_xr_texture`), whose float image the submissions decode Apple's bytes into and encode back, so the CPU,
/// CoreGraphics and every other process read and write the surface in Apple's encoding. It takes the index of a texture
/// shaders write: the conversion reaches its image through its storage element.
fn over_buffer_xr(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    asked: rt::PixelFormat,
    offset: u64,
    bytes_per_row: u64,
    planes: Option<rt::XrPlanes>,
    swizzle: u32,
) -> Result<*mut NmbTexture, String> {
    let b = get(buffer)?;
    let d = device_of(b.device);
    let (mut desc, source) = descriptor(descriptor_, swizzle)?;
    desc.pixel_format = asked;
    let usage = desc.usage | TextureUsage::SHADER_WRITE;
    let (t, index) =
        at_index(d, super::stored(asked), usage, |i| b.buffer.new_xr_texture(&desc, i, offset, bytes_per_row, planes))
            .map_err(|w| format!("extended-range texture over a buffer: {w}"))?;
    let mut texture = NmbTexture::new(t, d, index, source, b.key);
    // (the two-plane form's CPU access is refused: `xr_rows`)
    texture.xr_over = Some(XrOver { buffer: b.buffer.clone(), offset, bytes_per_row });
    Ok(boxed(texture))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_buffer_swizzle(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    _iosurface: bool,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || over_buffer(buffer, descriptor_, offset, bytes_per_row, swizzle))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_buffer(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    iosurface: bool,
) -> *mut NmbTexture {
    nmb_texture_new_on_buffer_swizzle(buffer, descriptor_, offset, bytes_per_row, iosurface, 0)
}

/// `newTextureWithDescriptor:iosurface:plane:`: two-plane YCbCr/RGB formats (`YCBCR8_420_2P`, `YCBCR8_420_2P_sRGB`,
/// `RGB8_420_2P`, 10-bit unpacked/packed, 4:2:2/4:4:4) use rt patch 0011's GPU compute conversion (`Buffer::new_ycbcr_texture`);
/// single-plane views of a multi-plane surface (such as plane 0 `R8Unorm` / plane 1 `RG8Unorm` of NV12 video) go straight to
/// `over_buffer`.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_surface_swizzle(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    pixel_format: u32,
    _plane: u64,
    _width: u64,
    _height: u64,
    chroma_offset: u64,
    chroma_bytes_per_row: u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        let asked = raw::<rt::PixelFormat>(get(descriptor_)?.format, "pixel format")?;
        if chroma_bytes_per_row != 0
            && matches!(asked, rt::PixelFormat::RGB10A82PXR10 | rt::PixelFormat::RGB10A82PXR10SRGB)
        {
            // Plane 0 of BGR10_XR words, plane 1 of alpha bytes (the frontend's b3a8Planes).
            let planes = rt::XrPlanes { alpha_offset: chroma_offset, alpha_bytes_per_row: chroma_bytes_per_row };
            return over_buffer_xr(buffer, descriptor_, asked, offset, bytes_per_row, Some(planes), swizzle);
        }
        if chroma_bytes_per_row != 0 && metal2vulkan::metal::format::ycbcr_format(asked).is_some() {
            let b = get(buffer)?;
            let d = device_of(b.device);
            let (mut desc, source) = descriptor(descriptor_, swizzle)?;
            desc.pixel_format = asked;
            let spec = rt::YcbcrSpec {
                luma_offset: offset,
                luma_bytes_per_row: bytes_per_row,
                chroma_offset,
                chroma_bytes_per_row,
                fourcc: pixel_format,
            };
            let (t, index) = at_index(d, desc.pixel_format, desc.usage, |i| b.buffer.new_ycbcr_texture(&desc, i, spec))
                .map_err(|w| format!("ycbcr texture over a surface: {w}"))?;
            return Ok(boxed(NmbTexture::new(t, d, index, source, b.key)));
        }
        over_buffer(buffer, descriptor_, offset, bytes_per_row, swizzle)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_surface(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    pixel_format: u32,
    plane: u64,
    width: u64,
    height: u64,
    chroma_offset: u64,
    chroma_bytes_per_row: u64,
) -> *mut NmbTexture {
    nmb_texture_new_on_surface_swizzle(
        buffer,
        descriptor_,
        offset,
        bytes_per_row,
        pixel_format,
        plane,
        width,
        height,
        chroma_offset,
        chroma_bytes_per_row,
        0,
    )
}

/// `newLinearTextureWithDescriptor:offset:bytesPerRow:bytesPerImage:` (Apple SPI): as over a buffer, of one image.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_linear_swizzle(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    _bytes_per_image: u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || over_buffer(buffer, descriptor_, offset, bytes_per_row, swizzle))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_linear(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    bytes_per_image: u64,
) -> *mut NmbTexture {
    nmb_texture_new_linear_swizzle(buffer, descriptor_, offset, bytes_per_row, bytes_per_image, 0)
}

fn view(
    texture: *mut NmbTexture,
    format: u64,
    kind: Option<u64>,
    levels: *const u64,
    slices: *const u64,
    swizzle: Option<u32>,
) -> Result<*mut NmbTexture, String> {
    let t = get(texture)?;
    let d = device_of(t.device);
    let parent = t.texture.descriptor();
    let asked = format;
    let raw_fmt = raw::<rt::PixelFormat>(format, "pixel format")?;
    let is_ycbcr = metal2vulkan::metal::format::ycbcr_format(raw_fmt).is_some();
    let is_xr = rt::XrEncoding::of(raw_fmt).is_some();
    let format = if is_ycbcr { rt::PixelFormat::RGBA16Float } else { super::stored(raw_fmt) };
    let (kind, l, s) = match kind {
        None => {
            let slices = match parent.texture_type {
                TextureType::Cube | TextureType::CubeArray => parent.array_length * 6,
                _ => parent.array_length,
            };
            (parent.texture_type, 0..parent.mipmap_level_count, 0..slices)
        }
        Some(kind) => {
            let (l, s) = (words(levels, 2, "levels")?, words(slices, 2, "slices")?);
            let l = u32_of(l[0], "level")?..u32_of(l[0].checked_add(l[1]).ok_or("levels overflow")?, "level")?;
            let s = u32_of(s[0], "slice")?..u32_of(s[0].checked_add(s[1]).ok_or("slices overflow")?, "slice")?;
            (raw::<TextureType>(kind, "texture type")?, l, s)
        }
    };
    let swizzle_channels = swizzle.map(|w| {
        let channel =
            |shift: u32| raw::<TextureSwizzle>(((w >> shift) & 0xff) as u64, "texture swizzle").expect("a swizzle");
        TextureSwizzleChannels { red: channel(0), green: channel(8), blue: channel(16), alpha: channel(24) }
    });
    let (v, index) = at_index(d, format, parent.usage, |i| {
        if is_ycbcr {
            t.texture.new_ycbcr_texture_view(raw_fmt, kind, l, s, swizzle_channels, i)
        } else if is_xr {
            t.texture.new_xr_texture_view(raw_fmt, kind, l, s, swizzle_channels, i)
        } else {
            match swizzle_channels {
                None => t.texture.new_texture_view(format, kind, l, s, i),
                Some(channels) => t.texture.new_texture_view_with_swizzle(format, kind, l, s, channels, i),
            }
        }
    })
    .map_err(|w| format!("texture view: {w}"))?;
    let mut out = NmbTexture::new(
        v,
        d,
        index,
        &NmbTextureDescriptor {
            kind: 0,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            levels: 0,
            samples: 0,
            array_length: 0,
            usage: 0,
            options: t.options,
            rotation: t.rotation,
            framebuffer_only: t.framebuffer_only as u64,
            is_drawable: 0,
        },
        t.key,
    );
    out.framebuffer_only = t.framebuffer_only;
    out.asked = asked;
    if is_xr {
        out.xr_over = t.xr_over.clone();
    }
    Ok(boxed(out))
}

/// A view of `texture`: of the whole texture as `format` where `whole`, else of `levels` and `slices` (start, count) as `format`
/// and `kind`.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_view(
    texture: *mut NmbTexture,
    format: u64,
    kind: u64,
    levels: *const u64,
    slices: *const u64,
    whole: bool,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || view(texture, format, (!whole).then_some(kind), levels, slices, None))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_view_swizzle(
    texture: *mut NmbTexture,
    format: u64,
    kind: u64,
    levels: *const u64,
    slices: *const u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        for shift in [0, 8, 16, 24] {
            raw::<TextureSwizzle>(((swizzle >> shift) & 0xff) as u64, "texture swizzle")?;
        }
        view(texture, format, Some(kind), levels, slices, Some(swizzle))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_set_purgeable_state(texture: *const NmbTexture, state: u64) -> u64 {
    guard(0, || Ok(purgeable(&get(texture)?.purgeable, state)))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_release(texture: *mut NmbTexture) {
    release(texture)
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_describe(texture: *const NmbTexture, out: *mut NmbTextureDescriptor) {
    guard((), || {
        let t = get(texture)?;
        let d = t.texture.descriptor();
        let out = get_mut(out)?;
        *out = NmbTextureDescriptor {
            kind: d.texture_type.as_raw() as u64,
            format: if t.asked != 0 { t.asked } else { d.pixel_format.as_raw() as u64 },
            width: d.width as u64,
            height: d.height as u64,
            depth: d.depth as u64,
            levels: d.mipmap_level_count as u64,
            samples: d.sample_count as u64,
            array_length: d.array_length as u64,
            usage: d.usage.as_raw() as u64,
            options: t.options,
            rotation: t.rotation,
            framebuffer_only: t.framebuffer_only as u64,
            is_drawable: t.is_drawable as u64,
        };
        Ok(())
    })
}

fn region(r: *const u64) -> Result<rt::Region, String> {
    let r = words(r, 6, "region")?;
    Ok(rt::Region {
        origin: [u32_of(r[0], "x")?, u32_of(r[1], "y")?, u32_of(r[2], "z")?],
        size: [u32_of(r[3], "width")?, u32_of(r[4], "height")?, u32_of(r[5], "depth")?],
    })
}

/// Whether a texture's asked pixel format is any extended-range form (including two-plane).
fn is_xr_asked(t: &NmbTexture) -> bool {
    raw::<rt::PixelFormat>(t.asked, "pixel format").ok().and_then(rt::XrEncoding::of).is_some()
}

/// The extended-range form a texture's CPU bytes are in, where rt holds them otherwise: Apple's `BGR10_XR` and
/// `BGRA10_XR` (and `_sRGB`) in `RGBA16Float` (`super::stored`). The two-plane form is not converted here.
fn xr_form(t: &NmbTexture) -> Option<rt::XrEncoding> {
    let asked = raw::<rt::PixelFormat>(t.asked, "pixel format").ok()?;
    rt::XrEncoding::of(asked).filter(|e| e.form != rt::XrForm::Planes)
}

/// The rows of a CPU access to an extended-range texture: `(width, rows, height)` of `region` (its depth's images one
/// after another), where `level` and `slice` are 0 for one over a buffer.
fn xr_rows(t: &NmbTexture, r: &rt::Region, level: u64, slice: u64) -> Result<(usize, usize, usize), String> {
    if t.xr_over.is_some() && (level != 0 || slice != 0 || r.size[2] != 1 || r.origin[2] != 0) {
        return Err("an extended-range texture over a buffer has one level and slice".into());
    }
    if xr_form(t).is_none() {
        return Err("a two-plane extended-range texture takes no CPU bytes".into());
    }
    Ok((r.size[0] as usize, (r.size[1] * r.size[2]) as usize, r.size[1] as usize))
}

/// Where row `row` (of `height` a depth image) of a CPU access starts in the caller's bytes.
fn xr_at(row: usize, height: usize, bytes_per_row: u64, bytes_per_image: u64) -> usize {
    (row / height) * bytes_per_image as usize + (row % height) * bytes_per_row as usize
}

/// `replaceRegion` of Apple's extended-range bytes: over a buffer, into the buffer itself (its image is decoded from it at
/// its next use); else decoded into the `RGBA16Float` rt holds the texture in.
fn xr_replace(
    t: &NmbTexture,
    r: rt::Region,
    level: u64,
    slice: u64,
    src: &[u8],
    bytes_per_row: u64,
    bytes_per_image: u64,
) -> Result<(), String> {
    let (w, rows, height) = xr_rows(t, &r, level, slice)?;
    let enc = xr_form(t).ok_or("not an extended-range form")?;
    let texel = enc.texel_bytes() as usize;
    let row_of = |row: usize| -> Result<&[u8], String> {
        let at = xr_at(row, height, bytes_per_row, bytes_per_image);
        src.get(at..at + w * texel).ok_or_else(|| "the bytes are shorter than the region".to_string())
    };
    if let Some(over) = &t.xr_over {
        let host = over.buffer.contents().ok_or("the buffer has no contents")?;
        let start = over.offset + u64::from(r.origin[1]) * over.bytes_per_row + u64::from(r.origin[0]) * texel as u64;
        let span = (rows as u64 - 1) * over.bytes_per_row + (w * texel) as u64;
        if start + span > over.buffer.length() {
            return Err("the region is outside the buffer".into());
        }
        for row in 0..rows {
            let from = row_of(row)?;
            // SAFETY: the row lies in the buffer (checked above), whose contents live while it does.
            unsafe {
                let to = host.as_ptr().add((start + row as u64 * over.bytes_per_row) as usize);
                std::ptr::copy_nonoverlapping(from.as_ptr(), to, from.len());
            }
        }
        return over.buffer.did_modify_range(start, span).map_err(e("replace region"));
    }
    let mut halves = Vec::with_capacity(w * rows * 8);
    for row in 0..rows {
        for texel_bytes in row_of(row)?.chunks_exact(texel) {
            for v in enc.decode_texel(texel_bytes, 0) {
                halves.extend_from_slice(&rt::half_bits(v).to_le_bytes());
            }
        }
    }
    // SAFETY: `halves` lives across the call.
    let host = unsafe { rt::HostBytes::from_raw(halves.as_ptr(), halves.len()) };
    let row = (w * 8) as u64;
    t.texture
        .replace_region(r, u32_of(level, "level")?, u32_of(slice, "slice")?, host, row, row * height as u64)
        .map_err(e("replace region"))
}

/// `getBytes` of an extended-range texture in Apple's bytes: over a buffer, from the buffer (the copy back of each command
/// that wrote its image encodes into it); else encoded from the `RGBA16Float` rt holds.
fn xr_get(
    t: &NmbTexture,
    r: rt::Region,
    level: u64,
    slice: u64,
    out: &mut [u8],
    bytes_per_row: u64,
    bytes_per_image: u64,
) -> Result<(), String> {
    let (w, rows, height) = xr_rows(t, &r, level, slice)?;
    let enc = xr_form(t).ok_or("not an extended-range form")?;
    let texel = enc.texel_bytes() as usize;
    let mut row_out = |row: usize, bytes: &[u8]| -> Result<(), String> {
        let at = xr_at(row, height, bytes_per_row, bytes_per_image);
        out.get_mut(at..at + bytes.len()).ok_or("the bytes are shorter than the region")?.copy_from_slice(bytes);
        Ok(())
    };
    if let Some(over) = &t.xr_over {
        let host = over.buffer.contents().ok_or("the buffer has no contents")?;
        let start = over.offset + u64::from(r.origin[1]) * over.bytes_per_row + u64::from(r.origin[0]) * texel as u64;
        if start + (rows as u64 - 1) * over.bytes_per_row + (w * texel) as u64 > over.buffer.length() {
            return Err("the region is outside the buffer".into());
        }
        for row in 0..rows {
            // SAFETY: the row lies in the buffer (checked above), whose contents live while it does.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    host.as_ptr().add((start + row as u64 * over.bytes_per_row) as usize),
                    w * texel,
                )
            };
            row_out(row, bytes)?;
        }
        return Ok(());
    }
    let mut halves = vec![0u8; w * rows * 8];
    let row = (w * 8) as u64;
    t.texture
        .get_bytes(&mut halves, row, row * height as u64, r, u32_of(level, "level")?, u32_of(slice, "slice")?)
        .map_err(e("get bytes"))?;
    let mut bytes = vec![0u8; w * texel];
    for (n, src) in halves.chunks_exact(w * 8).enumerate() {
        for (x, h) in src.chunks_exact(8).enumerate() {
            let v = [0, 2, 4, 6].map(|i| rt::half_value(u16::from_le_bytes([h[i], h[i + 1]])));
            enc.encode_texel(v, &mut bytes[x * texel..(x + 1) * texel]);
        }
        row_out(n, &bytes)?;
    }
    Ok(())
}

/// For 1D `replaceRegion`/`getBytes` with `bytesPerRow == 0`, the frontend's `row * rows` length is 0; compute the exact
/// tightly packed `width * texel_bytes` span so 1D textures work without over-reading past the caller's buffer.
fn effective_length(t: &NmbTexture, r: &rt::Region, bytes_per_row: u64, length: u64) -> u64 {
    if length != 0 || bytes_per_row != 0 || r.size[1] > 1 || r.size[2] > 1 {
        return length;
    }
    let pf = t.texture.descriptor().pixel_format;
    let info = device_of(t.device).device.pixel_format_info(pf.as_raw() as u64);
    let texel = if let Some(enc) = xr_form(t) {
        u64::from(enc.texel_bytes())
    } else if info.flags & 0x400 == 0 {
        info.words[0]
    } else {
        0
    };
    u64::from(r.size[0]).saturating_mul(texel)
}

/// # Safety
/// `bytes` holds `length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_texture_replace(
    texture: *mut NmbTexture,
    region_words: *const u64,
    level: u64,
    slice: u64,
    bytes: *const c_void,
    bytes_per_row: u64,
    bytes_per_image: u64,
    length: u64,
) -> bool {
    guard(false, || {
        if bytes.is_null() {
            return Err("null bytes".into());
        }
        let t = get(texture)?;
        let r = region(region_words)?;
        let len = effective_length(t, &r, bytes_per_row, length);
        if t.xr_over.is_some() || is_xr_asked(t) {
            // SAFETY: the caller's contract.
            let src = unsafe { std::slice::from_raw_parts(bytes as *const u8, len as usize) };
            xr_replace(t, r, level, slice, src, bytes_per_row, bytes_per_image)?;
            return Ok(true);
        }
        // SAFETY: the caller's contract.
        let host = unsafe { rt::HostBytes::from_raw(bytes as *const u8, len as usize) };
        t.texture
            .replace_region(r, u32_of(level, "level")?, u32_of(slice, "slice")?, host, bytes_per_row, bytes_per_image)
            .map_err(e("replace region"))?;
        Ok(true)
    })
}

/// # Safety
/// `bytes` holds `length` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_texture_get_bytes(
    texture: *const NmbTexture,
    bytes: *mut c_void,
    bytes_per_row: u64,
    bytes_per_image: u64,
    length: u64,
    region_words: *const u64,
    level: u64,
    slice: u64,
) -> bool {
    guard(false, || {
        if bytes.is_null() {
            return Err("null bytes".into());
        }
        let t = get(texture)?;
        let r = region(region_words)?;
        let len = effective_length(t, &r, bytes_per_row, length);
        // SAFETY: the caller's contract.
        let out = unsafe { std::slice::from_raw_parts_mut(bytes as *mut u8, len as usize) };
        if t.xr_over.is_some() || is_xr_asked(t) {
            xr_get(t, r, level, slice, out, bytes_per_row, bytes_per_image)?;
            return Ok(true);
        }
        t.texture
            .get_bytes(out, bytes_per_row, bytes_per_image, r, u32_of(level, "level")?, u32_of(slice, "slice")?)
            .map_err(e("get bytes"))?;
        Ok(true)
    })
}

/// A texture in the heap, placed as `nmb_heap_new_buffer` places a buffer (`u64::MAX`: the heap places it).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_new_texture_swizzle(
    heap: *const NmbHeap,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        let h = get(heap)?;
        let d = device_of(h.device);
        let (mut desc, source) = descriptor(descriptor_, swizzle)?;
        desc.storage_mode = Options(h.options).storage_mode();
        let (at, placed) = if offset == u64::MAX {
            let sa = d.device.heap_texture_size_and_align(&desc).map_err(e("heap texture size"))?;
            let size = sa.size.div_ceil(sa.align.max(1)) * sa.align.max(1);
            let at = h.inner.place(size, sa.align).ok_or("the heap has no room")?;
            (at, Some((at, size)))
        } else {
            (offset, None)
        };
        match at_index(d, desc.pixel_format, desc.usage, |i| d.device.new_heap_texture(&desc, i, h.inner.range(), at)) {
            Ok((t, index)) => {
                let end = placed.map_or(h.inner.size, |(_, size)| at.saturating_add(size));
                let key = MemoryKey::Block { block: h.inner.block.id.get() as u64, start: at, end };
                let mut out = NmbTexture::new(t, d, index, source, key);
                out.options = h.options;
                out.heap = Some((h.inner.clone(), placed));
                Ok(boxed(out))
            }
            Err(why) => {
                if let Some(range) = placed {
                    h.inner.free(range);
                }
                Err(format!("heap texture: {why}"))
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_new_texture(
    heap: *const NmbHeap,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
) -> *mut NmbTexture {
    nmb_heap_new_texture_swizzle(heap, descriptor_, offset, 0)
}

/// `heapTextureSizeAndAlignWithDescriptor:`: the size rounded up to a multiple of the alignment, as Metal's answers are (a heap
/// sized as the sum of its textures' answers then holds them; NativeMetal 0017).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_heap_texture_size_and_align(
    device: *const NmbDevice,
    descriptor_: *const NmbTextureDescriptor,
    out: *mut u64,
) -> bool {
    guard(false, || {
        let (desc, _) = descriptor(descriptor_, 0)?;
        let sa = get(device)?.device.heap_texture_size_and_align(&desc).map_err(e("heap texture size"))?;
        let align = sa.align.max(1);
        let out = words(out as *const u64, 2, "answer")?.as_ptr() as *mut u64;
        // SAFETY: the header's two words.
        unsafe { (*out, *out.add(1)) = (sa.size.div_ceil(align) * align, align) };
        Ok(true)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_resource_id(texture: *const NmbTexture) -> u64 {
    guard(0, || Ok(get(texture)?.texture.gpu_resource_id().to_bits()))
}

#[cfg(test)]
mod tests {
    use super::reached;
    use metal2vulkan_runtime::{PixelFormat as P, TextureUsage as U};

    #[test]
    fn depth_stencil_render_target_is_not_reached() {
        assert!(!reached(P::Depth32FloatStencil8, U::RENDER_TARGET));
        assert!(!reached(P::Depth16Unorm, U::RENDER_TARGET));
        assert!(!reached(P::Depth32Float, U::RENDER_TARGET));
        assert!(!reached(P::Stencil8, U::RENDER_TARGET));
        assert!(reached(P::Depth32FloatStencil8, U::RENDER_TARGET | U::SHADER_READ));
        assert!(reached(P::Depth32FloatStencil8, U::empty()));
        assert!(reached(P::BGRA8Unorm, U::RENDER_TARGET));
    }
}
