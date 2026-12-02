//! The GIF star on an unplayed video's poster. The poster has no `App` for
//! the star selector, so its cover gets a component node whose closure
//! Discord calls with one while rendering. No player is built.

use std::{
   cell::Cell,
   sync::{
      OnceLock,
      atomic::Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::favorite_media::{
   FavoriteMedia,
   POSTER_CONTEXT_CAP,
   POSTER_ELEMENT_CAP,
   PosterStar,
};

use super::{
   ENABLED,
   FOUND,
   Favorite,
   video,
};
use crate::gpui::{
   self,
   RawAnyElement,
};

/// `(cover, id, len) -> cover` or `(cover, child) -> cover`.
type CoverFn = unsafe extern "C" fn(usize, usize, usize) -> usize;
type ComponentFn =
   unsafe extern "C" fn(*mut u8, *const u8, usize, *mut usize, *const Vtable, usize) -> *mut u8;
type PushFn = unsafe extern "C" fn(usize, *mut u8) -> usize;
type CloneFn = unsafe extern "C" fn(*mut u8, *const u8) -> *mut u8;
type CallFn =
   unsafe extern "C" fn(*mut RawAnyElement, *const *mut Star, usize, usize) -> *mut RawAnyElement;

static COVER: OnceLock<CoverFn> = OnceLock::new();

/// The attachment renderer's arguments while it runs on this thread.
#[derive(Clone, Copy)]
pub(super) struct Media {
   pub id:      usize,
   pub item:    *const u8,
   pub context: *const u8,
   pub width:   f32,
   pub height:  f32,
}

thread_local! {
   static RENDERING: Cell<Option<Media>> = const { Cell::new(None) };
}

/// `Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>`'s vtable.
#[repr(C)]
struct Vtable {
   drop:      unsafe extern "C" fn(*mut *mut Star),
   size:      usize,
   align:     usize,
   call_once: CallFn,
   call_mut:  CallFn,
   call:      CallFn,
}

static VTABLE: Vtable = Vtable {
   drop: drop_star,
   size: size_of::<*mut Star>(),
   align: align_of::<*mut Star>(),
   // Discord only calls `Fn::call`; a `call_once` would leak the Star.
   call_once: call,
   call_mut: call,
   call,
};

#[repr(C, align(16))]
struct Context([u8; POSTER_CONTEXT_CAP]);

#[repr(C, align(16))]
struct Element([u8; POSTER_ELEMENT_CAP]);

struct Star {
   context:  Context,
   favorite: Favorite<'static>,
   id:       usize,
}

impl Drop for Star {
   fn drop(&mut self) {
      if let Some(poster) = FOUND.get().and_then(|found| found.poster.as_ref()) {
         // SAFETY: Discord's clone filled the context in `new`.
         unsafe {
            std::mem::transmute::<usize, unsafe extern "C" fn(*mut u8)>(poster.context_drop)(
               self.context.0.as_mut_ptr(),
            );
         }
      }
   }
}

pub(super) fn install(image: &Image<'static>, found: &FavoriteMedia) {
   let Some(poster) = &found.poster else {
      log::warn!("favorite poster: not located on this build, posters get no star");
      return;
   };
   // SAFETY: the locator checked this call returns the cover it takes first,
   // with at most two more integer arguments, which the detour passes on.
   // Installation runs before Discord's threads start.
   match unsafe { image.hook_call(poster.cover, &[], cover as *const () as usize) } {
      // SAFETY: the original target keeps the call's ABI.
      Ok(original) => {
         let _ = COVER.set(unsafe { std::mem::transmute::<usize, CoverFn>(original) });
      },
      Err(err) => log::warn!("favorite poster: {err}"),
   }
}

pub(super) fn rendering<R>(media: Media, f: impl FnOnce() -> R) -> R {
   let outer = RENDERING.replace(Some(media));
   let result = f();
   RENDERING.set(outer);
   result
}

extern "C" fn cover(node: usize, a: usize, b: usize) -> usize {
   // SAFETY: forwards Discord's arguments unchanged.
   let node = unsafe { COVER.wait()(node, a, b) };
   if !ENABLED.load(Ordering::Acquire) || !gpui::located() {
      return node;
   }
   let (Some(media), Some(found)) = (RENDERING.get(), FOUND.get()) else {
      return node;
   };
   // SAFETY: the renderer that recorded `media` is running, so it is live.
   unsafe { add_star(node, media, found) }.unwrap_or(node)
}

#[expect(clippy::cast_ptr_alignment, reason = "the allocation is usize-aligned")]
unsafe fn add_star(node: usize, media: Media, found: &FavoriteMedia) -> Option<usize> {
   let poster = found.poster.as_ref()?;
   // SAFETY: forwarded from the caller.
   let star = unsafe { Star::new(media, found, poster) }?;
   let key = format!("sunbird-star-{:x}", super::render::key(&star.favorite.src));
   let rc = gpui::host_alloc(3 * size_of::<usize>(), align_of::<usize>())?.cast::<usize>();
   // SAFETY: a fresh `RcBox { strong, weak, value }`, which Discord frees.
   unsafe {
      rc.write(1);
      rc.add(1).write(1);
      rc.add(2).write(Box::into_raw(star) as usize);
   }
   let mut element = Element([0; POSTER_ELEMENT_CAP]);
   // SAFETY: the locator checked these; the component takes the Rc and node,
   // and the push moves the `element_size`-byte component into the cover.
   unsafe {
      let fallback =
         std::mem::transmute::<usize, unsafe extern "C" fn() -> usize>(poster.node_new)();
      std::mem::transmute::<usize, ComponentFn>(poster.component)(
         element.0.as_mut_ptr(),
         key.as_ptr(),
         key.len(),
         rc,
         &raw const VTABLE,
         fallback,
      );
      Some(std::mem::transmute::<usize, PushFn>(poster.push)(
         node,
         element.0.as_mut_ptr(),
      ))
   }
}

impl Star {
   /// # Safety
   ///
   /// `media` holds the running renderer's live item and accessory context.
   unsafe fn new(media: Media, found: &FavoriteMedia, poster: &PosterStar) -> Option<Box<Self>> {
      let item = media.item;
      if item.is_null() || media.context.is_null() {
         return None;
      }
      // SAFETY: the context starts with the tag the locator read.
      if unsafe { media.context.cast::<u32>().read_unaligned() } == found.video.no_accessory {
         return None;
      }
      // SAFETY: a live MediaItem with the fields the locator validated.
      let favorite = unsafe {
         let favorite = item.add(found.favorite);
         if favorite.cast::<usize>().read_unaligned() == usize::MAX {
            let size = |field: usize, fallback: f32| {
               super::dimension(item.add(field)).unwrap_or_else(|| video::dimension(fallback))
            };
            Favorite::of_src(
               super::http_string(item.add(found.url))?,
               size(found.width, media.width),
               size(found.height, media.height),
               true,
            )
         } else {
            Favorite {
               video: true,
               ..Favorite::read(favorite, &found.gif)?
            }
         }
      };
      let mut star = Box::new(Self {
         context:  Context([0; POSTER_CONTEXT_CAP]),
         favorite: favorite.into_owned(),
         id:       media.id,
      });
      // SAFETY: the clone writes `context_size` bytes, within the buffer.
      unsafe {
         std::mem::transmute::<usize, CloneFn>(poster.context_clone)(
            star.context.0.as_mut_ptr(),
            media.context,
         );
      }
      Some(star)
   }
}

unsafe extern "C" fn drop_star(data: *mut *mut Star) {
   // SAFETY: Discord drops the value once, the Box `add_star` leaked.
   drop(unsafe { Box::from_raw(data.read()) });
}

/// `Fn::call(&self, (&mut Window, &mut App)) -> AnyElement`.
unsafe extern "C" fn call(
   out: *mut RawAnyElement,
   data: *const *mut Star,
   _window: usize,
   app: usize,
) -> *mut RawAnyElement {
   // SAFETY: the Rc holds the live Star until its drop.
   let star = unsafe { &*data.read() };
   let element = if ENABLED.load(Ordering::Acquire)
      && let Some(found) = FOUND.get()
   {
      let metadata = star.favorite.borrowed(&found.gif);
      // SAFETY: the Star's own context and Strings, and the rendering App.
      unsafe {
         video::star_layer(
            star.context.0.as_ptr(),
            metadata.0.as_ptr(),
            star.id,
            app,
            found,
         )
      }
   } else {
      None
   };
   // Discord needs an element back.
   if let Some(element) = element.or_else(|| gpui::div_any(gpui::raw_div()?)) {
      // SAFETY: `out` is Discord's AnyElement return slot.
      unsafe { out.write(element) };
   }
   out
}
