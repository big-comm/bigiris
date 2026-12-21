// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only HEIC/HEIF decoding through the system's libheif.
//!
//! The only crate of the image core with unsafe code, kept to the few libheif
//! calls below behind a safe API. libheif is opened with `dlopen` on the first
//! HEIC file instead of being linked: it pulls in several video codecs, which
//! would slow every start of the viewer and of its codec workers, and a system
//! without it still opens every other format.
//!
//! Only declarations stable since libheif 1.3 are used, all of the
//! `libheif.so.1` ABI.

#![warn(missing_docs)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::marker::PhantomData;
use std::ptr::{NonNull, null, null_mut};
use std::sync::OnceLock;

/// Why a HEIC file could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeifError {
    /// libheif is not installed or lacks a function this crate needs.
    #[error("opening HEIC needs the libheif library: {0}")]
    Unavailable(String),
    /// libheif refused the file; its own words.
    #[error("{0}")]
    Refused(String),
}

/// Colour description of the decoded pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Profile {
    /// An embedded ICC profile.
    Icc(Vec<u8>),
    /// ITU-T H.273 colour primaries and transfer characteristics.
    Cicp {
        /// Colour primaries code point.
        primaries: u32,
        /// Transfer characteristics code point.
        transfer: u32,
    },
}

/// Interleaved, tightly packed samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Samples {
    /// 8 bits per channel.
    Eight(Vec<u8>),
    /// Deeper sources, scaled to the full 16-bit range.
    Sixteen(Vec<u16>),
}

/// Decoded pixels, already rotated and mirrored as the file asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// RGBA when true, RGB otherwise.
    pub alpha: bool,
    /// The samples, `width * height * channels` of them.
    pub samples: Samples,
}

#[repr(C)]
struct RawError {
    code: c_int,
    subcode: c_int,
    message: *const c_char,
}

/// Leading fields of `heif_color_profile_nclx`, in its version 1 layout.
#[repr(C)]
struct RawNclx {
    version: u8,
    primaries: c_int,
    transfer: c_int,
}

/// Opaque `heif_context`, `heif_image_handle` and `heif_image`.
type Context = c_void;
type Handle = c_void;
type Image = c_void;

const COMPRESSION_HEVC: c_int = 1;
const COLORSPACE_RGB: c_int = 1;
const CHROMA_RGB: c_int = 10;
const CHROMA_RGBA: c_int = 11;
const CHROMA_RRGGBB_LE: c_int = 14;
const CHROMA_RRGGBBAA_LE: c_int = 15;
const CHANNEL_INTERLEAVED: c_int = 10;

/// Declares the function table and its loader, one libheif symbol per field.
macro_rules! library {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Library { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }

        impl Library {
            /// Resolve every symbol of the open library `so`.
            #[expect(unsafe_code, reason = "typed view of dlsym results")]
            fn resolve(so: NonNull<c_void>) -> Result<Self, String> {
                Ok(Self { $($name: {
                    let name = concat!(stringify!($name), "\0");
                    // SAFETY: `so` is a live dlopen handle (never closed) and
                    // `name` ends in NUL.
                    let symbol = unsafe { libc::dlsym(so.as_ptr(), name.as_ptr().cast()) };
                    if symbol.is_null() {
                        return Err(concat!("missing ", stringify!($name)).to_owned());
                    }
                    // SAFETY: the non-null symbol is libheif's function of this
                    // name, whose C prototype the field type repeats.
                    unsafe {
                        std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "C" fn($($arg),*) $(-> $ret)?,
                        >(symbol)
                    }
                },)* })
            }
        }
    };
}

/// The start of `heif_decoding_options`; libheif allocates the whole struct
/// and only ever appends fields.
#[repr(C)]
struct DecodingOptions {
    version: u8,
    ignore_transformations: u8,
    progress: [*const c_void; 3],
    progress_user_data: *mut c_void,
    convert_hdr_to_8bit: u8,
    strict_decoding: u8,
}

library! {
    heif_init: fn(*mut c_void) -> RawError;
    heif_have_decoder_for_format: fn(c_int) -> c_int;
    heif_context_alloc: fn() -> *mut Context;
    heif_context_free: fn(*mut Context);
    heif_context_read_from_memory_without_copy:
        fn(*mut Context, *const c_void, usize, *const c_void) -> RawError;
    heif_context_get_primary_image_handle: fn(*mut Context, *mut *mut Handle) -> RawError;
    heif_image_handle_release: fn(*const Handle);
    heif_image_handle_get_width: fn(*const Handle) -> c_int;
    heif_image_handle_get_height: fn(*const Handle) -> c_int;
    heif_image_handle_has_alpha_channel: fn(*const Handle) -> c_int;
    heif_image_handle_get_luma_bits_per_pixel: fn(*const Handle) -> c_int;
    heif_image_handle_get_raw_color_profile_size: fn(*const Handle) -> usize;
    heif_image_handle_get_raw_color_profile: fn(*const Handle, *mut c_void) -> RawError;
    heif_image_handle_get_nclx_color_profile: fn(*const Handle, *mut *mut RawNclx) -> RawError;
    heif_nclx_color_profile_free: fn(*mut RawNclx);
    heif_decoding_options_alloc: fn() -> *mut DecodingOptions;
    heif_decoding_options_free: fn(*mut DecodingOptions);
    heif_decode_image:
        fn(*const Handle, *mut *mut Image, c_int, c_int, *const DecodingOptions) -> RawError;
    heif_image_release: fn(*const Image);
    heif_image_get_width: fn(*const Image, c_int) -> c_int;
    heif_image_get_height: fn(*const Image, c_int) -> c_int;
    heif_image_get_bits_per_pixel_range: fn(*const Image, c_int) -> c_int;
    heif_image_get_plane_readonly: fn(*const Image, c_int, *mut c_int) -> *const u8;
}

/// The process-wide libheif, opened on first use and never closed.
fn library() -> Result<&'static Library, HeifError> {
    static LIBRARY: OnceLock<Result<Library, String>> = OnceLock::new();
    LIBRARY.get_or_init(load).as_ref().map_err(|reason| HeifError::Unavailable(reason.clone()))
}

#[expect(unsafe_code, reason = "opens and initializes the system library")]
fn load() -> Result<Library, String> {
    // SAFETY: a constant, NUL-terminated name; the library's initializers are
    // those of the distribution's libheif.
    let so = unsafe { libc::dlopen(c"libheif.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    let Some(so) = NonNull::new(so) else {
        // SAFETY: dlerror returns null or a string valid until the next dl*
        // call of this thread; it is copied at once.
        let reason = unsafe { text(libc::dlerror()) };
        return Err(reason);
    };
    let library = Library::resolve(so)?;
    // Arch builds the HEVC decoder in; Debian ships it as a plugin, which only
    // heif_init loads. Skipped when it is not needed: it would also load every
    // other codec plugin into the process.
    // SAFETY: plain calls without borrowed memory; null means default parameters.
    unsafe {
        if (library.heif_have_decoder_for_format)(COMPRESSION_HEVC) == 0 {
            check((library.heif_init)(null_mut())).map_err(|error| error.to_string())?;
        }
    }
    Ok(library)
}

/// Copy a C string; empty for null.
///
/// # Safety
///
/// `message` is null or points to a NUL-terminated string valid for this call.
#[expect(unsafe_code, reason = "reads a C string")]
unsafe fn text(message: *const c_char) -> String {
    if message.is_null() {
        return String::new();
    }
    // SAFETY: the caller's contract.
    // Some messages end in a line break; the report is one line.
    unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Turn libheif's status into a result, copying its message.
///
/// # Safety
///
/// `error` was just returned by libheif and nothing it belongs to was freed.
#[expect(unsafe_code, reason = "reads the message of a libheif status")]
unsafe fn check(error: RawError) -> Result<(), HeifError> {
    if error.code == 0 {
        return Ok(());
    }
    // SAFETY: libheif always sets a message, valid until the next call.
    let message = unsafe { text(error.message) };
    Err(HeifError::Refused(format!("{message} (libheif {}.{})", error.code, error.subcode)))
}

/// An open HEIC file and its primary image. Borrows the bytes, which libheif
/// reads in place.
pub struct HeifFile<'a> {
    library: &'static Library,
    context: NonNull<Context>,
    /// Null only while [`HeifFile::open`] is still building the value.
    handle: *mut Handle,
    data: PhantomData<&'a [u8]>,
}

impl Drop for HeifFile<'_> {
    #[expect(unsafe_code, reason = "frees what open() acquired")]
    fn drop(&mut self) {
        // SAFETY: both pointers came from libheif, are owned by `self` alone
        // and are released once; the handle goes before its context.
        unsafe {
            if !self.handle.is_null() {
                (self.library.heif_image_handle_release)(self.handle);
            }
            (self.library.heif_context_free)(self.context.as_ptr());
        }
    }
}

/// A decoded libheif image, released on drop.
struct Decoded(&'static Library, NonNull<Image>);

impl Drop for Decoded {
    #[expect(unsafe_code, reason = "frees the decoded image")]
    fn drop(&mut self) {
        // SAFETY: the image came from heif_decode_image and is released once.
        unsafe { (self.0.heif_image_release)(self.1.as_ptr()) }
    }
}

impl<'a> HeifFile<'a> {
    /// Parse the container in `data`; no pixels are decoded.
    ///
    /// # Errors
    ///
    /// [`HeifError::Unavailable`] without a usable libheif, and
    /// [`HeifError::Refused`] when `data` is not a HEIF file it accepts.
    #[expect(unsafe_code, reason = "libheif calls")]
    pub fn open(data: &'a [u8]) -> Result<Self, HeifError> {
        let library = library()?;
        // SAFETY: no arguments; null is handled below.
        let context = NonNull::new(unsafe { (library.heif_context_alloc)() })
            .ok_or_else(|| HeifError::Refused("out of memory".to_owned()))?;
        let mut file = Self { library, context, handle: null_mut(), data: PhantomData };
        // SAFETY: the context is live, and `data` outlives it through the
        // lifetime of `Self`; null options are the documented default.
        unsafe {
            check((library.heif_context_read_from_memory_without_copy)(
                context.as_ptr(),
                data.as_ptr().cast(),
                data.len(),
                null(),
            ))?;
            check((library.heif_context_get_primary_image_handle)(
                context.as_ptr(),
                &mut file.handle,
            ))?;
        }
        if file.handle.is_null() {
            return Err(HeifError::Refused("no primary image".to_owned()));
        }
        Ok(file)
    }

    /// Declared size of the primary image as displayed (after rotation).
    #[expect(unsafe_code, reason = "libheif calls")]
    pub fn dimensions(&self) -> (u32, u32) {
        // SAFETY: the handle is live for the whole life of `self`.
        let (w, h) = unsafe {
            (
                (self.library.heif_image_handle_get_width)(self.handle),
                (self.library.heif_image_handle_get_height)(self.handle),
            )
        };
        (u32::try_from(w).unwrap_or(0), u32::try_from(h).unwrap_or(0))
    }

    /// Whether [`HeifFile::decode`] returns RGBA.
    #[expect(unsafe_code, reason = "libheif call")]
    pub fn has_alpha(&self) -> bool {
        // SAFETY: the handle is live for the whole life of `self`.
        unsafe { (self.library.heif_image_handle_has_alpha_channel)(self.handle) != 0 }
    }

    /// Whether [`HeifFile::decode`] returns 16-bit samples: the source has
    /// more than 8 bits per channel.
    #[expect(unsafe_code, reason = "libheif call")]
    pub fn is_deep(&self) -> bool {
        // SAFETY: the handle is live for the whole life of `self`.
        unsafe { (self.library.heif_image_handle_get_luma_bits_per_pixel)(self.handle) > 8 }
    }

    /// The primary image's colour profile: ICC when embedded, else its code
    /// points. `None` when it has neither, or an ICC over `max_icc` bytes.
    #[expect(unsafe_code, reason = "libheif calls")]
    pub fn profile(&self, max_icc: usize) -> Option<Profile> {
        // SAFETY: the handle is live; libheif writes exactly the size it just
        // reported into the buffer, and hands over the nclx record, which is
        // read (its version 1 fields always exist) and freed once.
        unsafe {
            let size = (self.library.heif_image_handle_get_raw_color_profile_size)(self.handle);
            if size > 0 {
                if size > max_icc {
                    return None;
                }
                let mut icc = vec![0u8; size];
                let status = (self.library.heif_image_handle_get_raw_color_profile)(
                    self.handle,
                    icc.as_mut_ptr().cast(),
                );
                return check(status).ok().map(|()| Profile::Icc(icc));
            }
            let mut nclx: *mut RawNclx = null_mut();
            let status =
                (self.library.heif_image_handle_get_nclx_color_profile)(self.handle, &mut nclx);
            if check(status).is_err() || nclx.is_null() {
                return None;
            }
            let profile = Profile::Cicp {
                primaries: u32::try_from((*nclx).primaries).unwrap_or(0),
                transfer: u32::try_from((*nclx).transfer).unwrap_or(0),
            };
            (self.library.heif_nclx_color_profile_free)(nclx);
            Some(profile)
        }
    }

    /// Decode the primary image, upright.
    ///
    /// # Errors
    ///
    /// [`HeifError::Refused`] when the picture is damaged, uses a codec
    /// libheif cannot decode here, or comes back in an unexpected layout.
    #[expect(unsafe_code, reason = "libheif calls and the copy out of its buffer")]
    pub fn decode(&self) -> Result<Picture, HeifError> {
        let unexpected = || HeifError::Refused("unexpected pixel layout".to_owned());
        let alpha = self.has_alpha();
        let deep = self.is_deep();
        let chroma = match (deep, alpha) {
            (false, false) => CHROMA_RGB,
            (false, true) => CHROMA_RGBA,
            (true, false) => CHROMA_RRGGBB_LE,
            (true, true) => CHROMA_RRGGBBAA_LE,
        };
        let mut image: *mut Image = null_mut();
        // SAFETY: the handle is live. The options are libheif's own defaults,
        // which apply the file's rotation, mirroring and crop; they are freed
        // once, after the only call that reads them. `strict_decoding` exists
        // from version 3 on.
        let decoded = unsafe {
            let options = (self.library.heif_decoding_options_alloc)();
            // Else a file cut short decodes "successfully", its missing tiles
            // painted green.
            if let Some(options) = options.as_mut().filter(|options| options.version >= 3) {
                options.strict_decoding = 1;
            }
            let error = (self.library.heif_decode_image)(
                self.handle,
                &mut image,
                COLORSPACE_RGB,
                chroma,
                options,
            );
            (self.library.heif_decoding_options_free)(options);
            check(error)
        };
        decoded?;
        let image = Decoded(self.library, NonNull::new(image).ok_or_else(unexpected)?);
        let raw = image.1.as_ptr();
        let mut stride: c_int = 0;
        // SAFETY: `image` is live until the end of this function. The size is
        // read from the decoded plane, not from the size the file declares.
        let (width, height, depth, plane) = unsafe {
            (
                (self.library.heif_image_get_width)(raw, CHANNEL_INTERLEAVED),
                (self.library.heif_image_get_height)(raw, CHANNEL_INTERLEAVED),
                (self.library.heif_image_get_bits_per_pixel_range)(raw, CHANNEL_INTERLEAVED),
                (self.library.heif_image_get_plane_readonly)(raw, CHANNEL_INTERLEAVED, &mut stride),
            )
        };
        let size = |value: c_int| usize::try_from(value).ok().filter(|value| *value > 0);
        let (Some(columns), Some(rows), Some(stride)) = (size(width), size(height), size(stride))
        else {
            return Err(unexpected());
        };
        let sample = if deep { 2 } else { 1 };
        let row = columns
            .checked_mul(if alpha { 4 } else { 3 } * sample)
            .filter(|row| *row <= stride)
            .ok_or_else(unexpected)?;
        // The last row may lack its padding.
        let length = stride
            .checked_mul(rows - 1)
            .and_then(|skipped| skipped.checked_add(row))
            .filter(|length| isize::try_from(*length).is_ok())
            .ok_or_else(unexpected)?;
        if plane.is_null() || !(if deep { 9..=16 } else { 8..=8 }).contains(&depth) {
            return Err(unexpected());
        }
        // SAFETY: libheif's plane holds `rows` rows of `stride` bytes, each
        // with at least `row` bytes of samples, and lives as long as `image`.
        let plane = unsafe { std::slice::from_raw_parts(plane, length) };
        let lines = plane.chunks(stride).map(|line| &line[..row]);
        let samples = if deep {
            let max = (1u32 << depth) - 1;
            let widen = |pair: &[u8; 2]| {
                let value = u32::from(u16::from_le_bytes(*pair)).min(max);
                // At most 65535, since `value` is at most `max`.
                ((value * 65535 + max / 2) / max) as u16
            };
            let mut out = Vec::with_capacity(row / 2 * rows);
            lines.for_each(|line| out.extend(line.as_chunks::<2>().0.iter().map(widen)));
            Samples::Sixteen(out)
        } else {
            let mut out = Vec::with_capacity(row * rows);
            lines.for_each(|line| out.extend_from_slice(line));
            Samples::Eight(out)
        };
        // Both came from a positive c_int.
        Ok(Picture { width: columns as u32, height: rows as u32, alpha, samples })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_is_refused_not_crashed() {
        for bytes in [&b""[..], b"not an image", b"\0\0\0\x18ftypheic\0\0\0\0mif1heic"] {
            assert!(HeifFile::open(bytes).is_err());
        }
    }
}
