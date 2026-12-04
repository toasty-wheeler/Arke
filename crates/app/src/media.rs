//! Thumbnail and system icon cache, one per app, shared by all tabs and windows.
//!
//! - Thumbnails: 3 background threads read via `Fs::read` and decode with `arke_core::thumbs`.
//!   Each result is also kept compressed ([`arke_core::thumb_cache`]) in memory and on disk, so
//!   seeing it again costs a 0.1–0.2 ms decode instead of reading the original.
//! - System icons: 1 background thread (COM STA), only for `.exe`, `.lnk`, `.ico`.
//! - Both only on local fixed drives (cached per drive letter; the check itself runs in the
//!   background).
//! - The visible tab calls [`MediaStore::want`] every frame with visible items first; requests
//!   scrolled away are dropped before work starts (`arke_core::loader`).
//! - Decoded images have a small budget: least recently used ones are freed and removed from the GPU
//!   atlas, but never the ones on screen or one page around it. Scrolling back decodes them again
//!   from the compressed copy, on the UI thread while it fits in a few milliseconds.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use arke_core::Entry;
use arke_core::filetype::{
    MAX_THUMBNAIL_SOURCE, can_pdf_thumbnail, can_shell_thumbnail, can_thumbnail,
    can_video_thumbnail, wants_system_icon, wants_type_icon,
};
use arke_core::loader::Loader;
use arke_core::thumb_cache::{ThumbCache, ThumbKey};
use arke_core::thumbs::{SOURCE_SIZES, THUMBNAIL_SIZE, Thumbnail, decode_thumbnail};
use gpui::{App, AppContext, Context, Entity, Global, RenderImage, Task};
use parking_lot::Mutex;

use crate::explorer::Services;
use crate::shell::{Shell, ThumbnailTreatment};

/// System icon pixel size (the grid shows them at 64 px, the list at 16).
pub(crate) const SYSTEM_ICON_SIZE: u32 = 64;
/// Smallest size a picture is fitted to: views tell system icons (at most [`SYSTEM_ICON_SIZE`]
/// on their longest side) from pictures by size.
pub(crate) const MIN_FIT: u32 = SYSTEM_ICON_SIZE + 1;

/// `thumb` scaled down to `fit` device pixels on its longest side (`0`: unchanged), with a
/// Lanczos3 filter: as crisp as File Explorer's thumbnails (Catmull-Rom is visibly softer), and
/// without the GPU's linear blur.
pub(crate) fn fit_thumbnail(thumb: Option<Thumbnail>, fit: u32) -> Option<Thumbnail> {
    let t = thumb?;
    let longest = t.width.max(t.height);
    if fit == 0 || longest <= fit {
        return Some(t);
    }
    let scale = f64::from(fit) / f64::from(longest);
    let side = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
    let (w, h) = (side(t.width), side(t.height));
    let Some(source) = image::RgbaImage::from_raw(t.width, t.height, t.rgba.clone()) else {
        return Some(t);
    };
    let small = image::imageops::resize(&source, w, h, image::imageops::FilterType::Lanczos3);
    Some(Thumbnail {
        width: w,
        height: h,
        rgba: small.into_raw(),
    })
}

/// Size to ask Windows for a thumbnail at when `px` is wanted: never below 256 px, the size
/// Windows keeps in its own thumbnail cache (so asking costs no more) and scales well from.
/// Windows' own scaling to small sizes is soft; Arke scales the 256 px picture down itself.
const fn windows_thumbnail_size(px: u32) -> u32 {
    if px < WINDOWS_THUMBNAIL_SIZE {
        WINDOWS_THUMBNAIL_SIZE
    } else {
        px
    }
}

/// See [`windows_thumbnail_size`].
const WINDOWS_THUMBNAIL_SIZE: u32 = 256;

/// The picture for `key` as drawn, from the cache or made: the decoded thumbnail (cached, or made
/// by `make`) fitted to [`MediaKey::fit`], with the fitted copy cached too, so showing it again
/// (scrolling back) is a decode of a small picture and never another scaling. Background thread.
fn load_shown(key: &MediaKey, make: impl FnOnce() -> Option<Thumbnail>) -> Option<Thumbnail> {
    load_shown_with(key, make, |thumb| thumb)
}

/// [`load_shown`] for a video or another program's file: in the grid, dressed the way File
/// Explorer dresses its type ([`crate::thumb_dress`]: film strip, the type's icon in a corner),
/// so it isn't taken for a picture. Background thread.
fn load_shown_dressed(
    key: &MediaKey,
    shell: &dyn Shell,
    make: impl FnOnce() -> Option<Thumbnail>,
) -> Option<Thumbnail> {
    load_shown_with(key, make, |thumb| {
        let ext = key
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_lowercase();
        let (treatment, icon) = treatment(shell, &ext);
        crate::thumb_dress::dress(thumb, key.fit, treatment, icon.as_deref())
    })
}

/// Per extension: how File Explorer dresses its thumbnails, and the type's icon for it.
type Treatment = (ThumbnailTreatment, Option<Arc<Thumbnail>>);
static TREATMENTS: LazyLock<Mutex<HashMap<String, Treatment>>> = LazyLock::new(Mutex::default);

/// [`Shell::thumbnail_treatment`] of `ext` and, if it calls for one, the icon for the corner:
/// the program that opens the type (as File Explorer has it), else the type's icon. Asked once
/// per extension a run. Background thread.
fn treatment(shell: &dyn Shell, ext: &str) -> Treatment {
    if let Some(known) = TREATMENTS.lock().get(ext) {
        return known.clone();
    }
    let treatment = shell.thumbnail_treatment(ext);
    let icon = treatment
        .type_overlay
        .then(|| shell.opener_icon(ext).or_else(|| shell.type_icon(ext)))
        .flatten()
        .map(Arc::new);
    let known = (treatment, icon);
    TREATMENTS.lock().insert(ext.to_owned(), known.clone());
    known
}

/// The picture for `key` as drawn ([`load_shown`]), with `finish` applied to the fitted copy
/// before it is cached. Background thread.
fn load_shown_with(
    key: &MediaKey,
    make: impl FnOnce() -> Option<Thumbnail>,
    finish: impl FnOnce(Thumbnail) -> Thumbnail,
) -> Option<Thumbnail> {
    let source = key.thumb_key();
    if key.fit == 0 {
        return thumb_cache().load(&source, make);
    }
    thumb_cache().load(&key.shown_key(), || {
        fit_thumbnail(thumb_cache().load(&source, make), key.fit).map(finish)
    })
}

/// Path of a type icon's key: `*` can't be in a file name, so it never names a file.
const TYPE_ICON_PREFIX: &str = "*.";
/// Decoded pixel bytes kept beyond what is on screen and a page around it. A 192px thumbnail is
/// about 150 KB, so roughly 100 fit; the compressed copies cover the rest.
const CACHE_BUDGET: usize = 16 * 1024 * 1024;
/// Compressed thumbnails in memory: 5–15 KB each, so several thousand.
const COMPRESSED_BUDGET: usize = 48 * 1024 * 1024;
/// The disk cache folder's cap (`%LOCALAPPDATA%\Arke\thumbs`): tens of thousands of thumbnails.
const DISK_CAP: u64 = 256 * 1024 * 1024;
/// Time per frame for decoding compressed thumbnails on the UI thread (the rest go to the loader).
const SYNC_DECODE: Duration = Duration::from_millis(3);

/// Thumbnails the background loader was asked for (tests).
#[cfg(test)]
pub(crate) static THUMBNAIL_LOADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Compressed thumbnails in memory and on disk, for every window. Tests keep them in memory only.
pub(crate) fn thumb_cache() -> &'static ThumbCache {
    static CACHE: OnceLock<ThumbCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let dir = std::env::var_os("LOCALAPPDATA")
            .filter(|_| !cfg!(test))
            .map(|d| PathBuf::from(d).join("Arke").join("thumbs"));
        ThumbCache::new(COMPRESSED_BUDGET, dir.map(|d| (d, DISK_CAP)))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MediaKind {
    Thumbnail,
    SystemIcon,
    /// A video's thumbnail: a frame, from Windows, made in a separate process (`thumb_host.rs`).
    Video,
    /// A PDF's first page, rendered by Windows in process (the same renderer as the preview).
    Pdf,
    /// Another type's thumbnail from the handler a program registered with Windows (PureRef,
    /// Clip Studio, codecs), made in a separate process like videos (`thumb_host.rs`).
    Shell,
}

impl MediaKind {
    /// A picture of the content (shown like a photo), not an icon.
    /// Dressed in the grid the way File Explorer dresses its type ([`load_shown_dressed`]).
    const fn is_dressed(self) -> bool {
        matches!(self, Self::Video | Self::Shell)
    }

    pub(crate) const fn is_picture(self) -> bool {
        matches!(
            self,
            Self::Thumbnail | Self::Video | Self::Pdf | Self::Shell
        )
    }
}

/// File path plus mtime and size: an edited file gets a new key and never a stale thumbnail.
/// Thumbnails also carry the size they are decoded at (one of [`SOURCE_SIZES`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MediaKey {
    pub(crate) path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    pub(crate) kind: MediaKind,
    /// Longest side to decode a thumbnail at; 0 for system icons.
    px: u32,
    /// Longest side it is drawn at, in device pixels; 0 to draw it as decoded. The decoded
    /// thumbnail ([`Self::px`], one of a few fixed sizes so the caches are shared) is scaled to
    /// this once, with a good filter, on the loader thread: the GPU scales images with a plain
    /// linear filter and no mipmaps, which made every thumbnail drawn smaller than decoded look
    /// soft (88 px tiles drawn from 96 px pictures), and broke up thin lines.
    fit: u32,
}

/// Per extension: whether the registered icon is the file itself (so no type icon exists), as
/// far as the background lookup ([`start_icon_probe`]) has found out; `false` until it answers.
#[derive(Default)]
struct PerFileIcons {
    known: HashMap<String, bool>,
    asked: HashSet<String>,
}

static PER_FILE_ICONS: LazyLock<Mutex<PerFileIcons>> = LazyLock::new(Mutex::default);
static PROBE: OnceLock<flume::Sender<String>> = OnceLock::new();

fn icon_is_per_file(ext: &str) -> bool {
    let mut state = PER_FILE_ICONS.lock();
    if let Some(&known) = state.known.get(ext) {
        return known;
    }
    if let Some(probe) = PROBE.get()
        && state.asked.insert(ext.to_owned())
    {
        let _ = probe.send(ext.to_owned());
    }
    drop(state);
    false
}

/// Starts the thread that reads the `DefaultIcon` registered for each extension asked about
/// (`source`; the registry is never read on the UI thread). `changed` runs after answers
/// arrived, so views ask for the right icons.
pub(crate) fn start_icon_probe(
    source: impl Fn(&str) -> Option<String> + Send + 'static,
    changed: impl Fn() + Send + 'static,
) {
    let (tx, rx) = flume::unbounded::<String>();
    if PROBE.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("icon-probe".into())
        .spawn(move || {
            while let Ok(ext) = rx.recv() {
                let per_file = source(&ext)
                    .is_some_and(|icon| arke_core::filetype::default_icon_is_the_file(&icon));
                PER_FILE_ICONS.lock().known.insert(ext, per_file);
                changed();
            }
        });
    if let Err(e) = spawned {
        log::warn!("icon probe thread: {e}");
    }
}

/// Per extension: whether a program registered a thumbnail handler for the type with Windows, as
/// far as the background lookup ([`start_thumbnailer_probe`]) has found out; `false` until it
/// answers.
static THUMBNAILERS: LazyLock<Mutex<PerFileIcons>> = LazyLock::new(Mutex::default);
static THUMBNAILER_PROBE: OnceLock<flume::Sender<String>> = OnceLock::new();

fn has_thumbnailer(ext: &str) -> bool {
    let mut state = THUMBNAILERS.lock();
    if let Some(&known) = state.known.get(ext) {
        return known;
    }
    if let Some(probe) = THUMBNAILER_PROBE.get()
        && state.asked.insert(ext.to_owned())
    {
        let _ = probe.send(ext.to_owned());
    }
    drop(state);
    false
}

/// Whether `entry` gets a thumbnail from a program's registered handler; `None` while the lookup
/// for its type hasn't answered yet (it is asked for then).
pub(crate) fn shell_thumbnail_known(entry: &Entry) -> Option<bool> {
    if !can_shell_thumbnail(entry) {
        return Some(false);
    }
    let ext = entry.extension();
    if let Some(&known) = THUMBNAILERS.lock().known.get(ext) {
        return Some(known);
    }
    has_thumbnailer(ext);
    // No lookup running (tests, or it couldn't start): nothing will answer
    if THUMBNAILER_PROBE.get().is_some() {
        None
    } else {
        Some(false)
    }
}

/// Starts the thread that looks up whether each extension asked about has a thumbnail handler
/// (`source`; the registry is never read on the UI thread). `changed` runs after answers
/// arrived, so views ask for the thumbnails.
pub(crate) fn start_thumbnailer_probe(
    source: impl Fn(&str) -> bool + Send + 'static,
    changed: impl Fn() + Send + 'static,
) {
    let (tx, rx) = flume::unbounded::<String>();
    if THUMBNAILER_PROBE.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("thumbnailer-probe".into())
        .spawn(move || {
            while let Ok(ext) = rx.recv() {
                let found = source(&ext);
                THUMBNAILERS.lock().known.insert(ext, found);
                if found {
                    changed();
                }
            }
        });
    if let Err(e) = spawned {
        log::warn!("thumbnailer probe thread: {e}");
    }
}

impl MediaKey {
    /// Whether (and which) media this item needs, with thumbnails at the default size. With
    /// `thumbnails` false (Details view) only system icons.
    pub(crate) fn for_entry(dir: &Path, entry: &Entry, thumbnails: bool) -> Option<Self> {
        Self::sized(dir, entry, thumbnails.then_some(THUMBNAIL_SIZE))
    }

    /// Like [`Self::for_entry`], with thumbnails decoded at `thumbnail_px` (`None`: no
    /// thumbnails). `entry.name` may be a nested tree row's relative path.
    pub(crate) fn sized(dir: &Path, entry: &Entry, thumbnail_px: Option<u32>) -> Option<Self> {
        Self::at(dir.join(&*entry.name), entry, thumbnail_px)
    }

    /// Key for the file at `path` (whose listing entry is `entry`).
    pub(crate) fn at(path: PathBuf, entry: &Entry, thumbnail_px: Option<u32>) -> Option<Self> {
        if let Some(px) = thumbnail_px
            && can_shell_thumbnail(entry)
            && has_thumbnailer(entry.extension())
        {
            // A program's own thumbnail handler (PureRef, Clip Studio, …). Until it arrives, or if
            // it can't make one, the view shows the type icon ([`Self::fallback`]).
            return Some(Self {
                path,
                modified: entry.modified,
                size: entry.size,
                kind: MediaKind::Shell,
                px,
                fit: 0,
            });
        }
        if wants_type_icon(entry)
            && !entry.is_cloud_placeholder()
            && icon_is_per_file(entry.extension())
        {
            // The registered icon is the file's own (`%1`): ask for this file, like `.ico`. Not
            // for an online-only cloud file: reading it would download it.
            return Some(Self {
                path,
                modified: entry.modified,
                size: entry.size,
                kind: MediaKind::SystemIcon,
                px: 0,
                fit: 0,
            });
        }
        if let Some(key) = Self::type_icon(entry) {
            return Some(key);
        }
        let (kind, px) = if wants_system_icon(entry) {
            (MediaKind::SystemIcon, 0)
        } else if can_video_thumbnail(entry) {
            (MediaKind::Video, thumbnail_px?)
        } else if can_pdf_thumbnail(entry) {
            (MediaKind::Pdf, thumbnail_px?)
        } else {
            (
                MediaKind::Thumbnail,
                thumbnail_px.filter(|_| can_thumbnail(entry))?,
            )
        };
        Some(Self {
            path,
            modified: entry.modified,
            size: entry.size,
            kind,
            px,
            fit: 0,
        })
    }

    /// Key for the icon Windows has for `entry`'s type ([`wants_type_icon`]): one per
    /// extension, shared by every file of that type. Reads no file, so also for folders where
    /// thumbnails and file icons aren't loaded (network shares).
    pub(crate) fn type_icon(entry: &Entry) -> Option<Self> {
        (wants_type_icon(entry)
            && (entry.is_cloud_placeholder() || !icon_is_per_file(entry.extension())))
        .then(|| Self {
            path: PathBuf::from(format!("{TYPE_ICON_PREFIX}{}", entry.extension())),
            modified: None,
            size: 0,
            kind: MediaKind::SystemIcon,
            px: 0,
            fit: 0,
        })
    }

    /// What to show in place of a shell thumbnail that isn't in (yet, or at all): the icon the
    /// item would have had without it.
    pub(crate) fn fallback(&self, entry: &Entry) -> Option<Self> {
        (self.kind == MediaKind::Shell).then(|| Self::at(self.path.clone(), entry, None))?
    }

    /// This key, drawn with its longest side `fit` device pixels (pictures only; system icons stay
    /// as they are). Never below [`MIN_FIT`], so a picture is never mistaken for an icon.
    pub(crate) fn fitted(mut self, fit: u32) -> Self {
        // Dressed ones are always fitted in the grid: that copy is the one dressed.
        if self.kind.is_picture() && (fit < self.px || self.kind.is_dressed()) {
            self.fit = fit.max(MIN_FIT);
        }
        self
    }

    /// The extension of a [`Self::type_icon`] key.
    fn type_icon_extension(&self) -> Option<&str> {
        self.path.to_str()?.strip_prefix(TYPE_ICON_PREFIX)
    }

    /// The cache key of the picture as drawn: fitted ([`Self::fit`]) where it is drawn smaller
    /// than decoded. Fitted sizes fall between the decode sizes, so never name a decoded one.
    fn shown_key(&self) -> ThumbKey {
        /// Marks a dressed copy's size, so it never names the plain picture at that size.
        const DRESSED: u32 = 1 << 31;
        let mut key = self.thumb_key();
        if self.fit > 0 {
            key.px = self.fit;
            if self.kind.is_dressed() {
                key.px |= DRESSED;
            }
        }
        key
    }

    /// The cache key of the picture as decoded (one of [`SOURCE_SIZES`]).
    fn thumb_key(&self) -> ThumbKey {
        ThumbKey {
            path: self.path.clone(),
            modified: self.modified,
            size: self.size,
            px: self.px,
        }
    }
}

enum MediaEvent {
    Loaded(MediaKey, Option<Thumbnail>),
    /// The thumbnail host couldn't be asked: nothing is kept, so the item is asked again the next
    /// time it's wanted (by then the host may start).
    Unavailable(MediaKey),
    LocalDisk(PathBuf, bool),
}

struct GlobalMedia(Entity<MediaStore>);

impl Global for GlobalMedia {}

pub(crate) struct MediaStore {
    services: Services,
    /// `None` means loading failed (not retried until the file changes)
    cache: HashMap<MediaKey, Option<Arc<RenderImage>>>,
    /// Recency order (oldest first)
    order: VecDeque<MediaKey>,
    bytes: usize,
    thumbs: Loader<MediaKey>,
    icons: Loader<MediaKey>,
    videos: Loader<MediaKey>,
    pdfs: Loader<MediaKey>,
    shells: Loader<MediaKey>,
    last_wanted: Vec<MediaKey>,
    /// Wanted by the main list (in priority order)
    main_wanted: Vec<MediaKey>,
    /// Wanted by the side column (column view's parent), queued after the main list
    side_wanted: Vec<MediaKey>,
    local_disk: HashMap<PathBuf, bool>,
    local_pending: HashSet<PathBuf>,
    tx: flume::Sender<MediaEvent>,
    _task: Task<()>,
}

/// Drive root (`C:\`); `None` for UNC or relative paths (never thumbnailed).
fn drive_root(path: &Path) -> Option<PathBuf> {
    match path.components().next()? {
        Component::Prefix(p) if matches!(p.kind(), std::path::Prefix::Disk(_)) => Some(
            PathBuf::from(format!("{}\\", p.as_os_str().to_string_lossy())),
        ),
        _ => None,
    }
}

pub(crate) fn to_render_image(t: Thumbnail) -> Option<Arc<RenderImage>> {
    let mut bgra = t.rgba;
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(t.width, t.height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Pixels with less alpha than this are ignored when judging an icon (rounding noise).
const FAINT_ALPHA: u8 = 16;
/// Brightest channel a "dark" glyph pixel may have.
const DARK_MAX: u8 = 96;
/// Widest spread between a pixel's channels for it to count as gray.
const GRAY_SPREAD: u8 = 24;

/// Whether BGRA `pixels` are a monochrome dark glyph: every visible pixel is a dark, near-gray
/// color. Windows hands out these for the light theme, and they vanish on a dark menu.
pub(crate) fn is_dark_mono(pixels: &[u8]) -> bool {
    let mut seen = false;
    for p in pixels.as_chunks::<4>().0 {
        if p[3] < FAINT_ALPHA {
            continue;
        }
        let hi = p[0].max(p[1]).max(p[2]);
        let lo = p[0].min(p[1]).min(p[2]);
        if hi > DARK_MAX || hi - lo > GRAY_SPREAD {
            return false;
        }
        seen = true;
    }
    seen
}

/// A Windows menu icon, with a copy drawn in the dark theme's text color when the icon is a dark
/// monochrome glyph. Made once, where the icon is decoded, not per frame.
#[derive(Clone)]
pub(crate) struct MenuIcon {
    image: Arc<RenderImage>,
    light_on_dark: Option<Arc<RenderImage>>,
}

impl MenuIcon {
    pub(crate) fn new(image: Arc<RenderImage>) -> Self {
        let light_on_dark = recolored(&image);
        Self {
            image,
            light_on_dark,
        }
    }

    /// The image to draw in the current theme.
    pub(crate) fn shown(&self) -> Arc<RenderImage> {
        match &self.light_on_dark {
            Some(twin) if crate::theme::is_dark() => Arc::clone(twin),
            _ => Arc::clone(&self.image),
        }
    }

    /// The icon as Windows gave it.
    pub(crate) const fn original(&self) -> &Arc<RenderImage> {
        &self.image
    }
}

/// `image` redrawn in the dark theme's text color, keeping each pixel's alpha, if it is a dark
/// monochrome glyph.
fn recolored(image: &RenderImage) -> Option<Arc<RenderImage>> {
    let size = image.size(0);
    let (w, h) = (
        u32::try_from(size.width.0).ok()?,
        u32::try_from(size.height.0).ok()?,
    );
    let bytes = image.as_bytes(0).filter(|b| is_dark_mono(b))?;
    let ink = crate::theme::dark_text();
    let [b, g, r] = [ink.b, ink.g, ink.r].map(|c| (c.clamp(0., 1.) * 255.).round() as u8);
    let mut pixels = bytes.to_vec();
    for p in pixels.as_chunks_mut::<4>().0 {
        p[..3].copy_from_slice(&[b, g, r]);
    }
    let buffer = image::RgbaImage::from_raw(w, h, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

impl MediaStore {
    /// Get the global media cache, creating it on first use.
    pub(crate) fn global(services: &Services, cx: &mut App) -> Entity<Self> {
        if let Some(g) = cx.try_global::<GlobalMedia>() {
            return g.0.clone();
        }
        let services = services.clone();
        let store = cx.new(|cx| Self::new(services, cx));
        cx.set_global(GlobalMedia(store.clone()));
        store
    }

    #[allow(clippy::too_many_lines, reason = "one short loader per kind of media")]
    fn new(services: Services, cx: &mut Context<Self>) -> Self {
        let (tx, rx) = flume::unbounded::<MediaEvent>();
        let thumbs = {
            let fs = Arc::clone(&services.fs);
            let tx = tx.clone();
            Loader::new("thumbnail", 3, move |key: &MediaKey| {
                #[cfg(test)]
                THUMBNAIL_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let thumb = load_shown(key, || {
                    fs.read(&key.path, MAX_THUMBNAIL_SOURCE)
                        .ok()
                        .and_then(|bytes| decode_thumbnail(&bytes, key.px.max(1)).ok())
                });
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        let icons = {
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            Loader::new("system-icon", 1, move |key: &MediaKey| {
                let icon = match key.type_icon_extension() {
                    Some(ext) => shell.type_icon(ext),
                    None => shell.file_icon(&key.path, SYSTEM_ICON_SIZE),
                };
                let _ = tx.send(MediaEvent::Loaded(key.clone(), icon));
            })
        };
        let videos = {
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            // Videos Windows had no thumbnail for: not asked again this run (each try can take
            // seconds, and a broken file stays broken). A changed file has a new key. Not when the
            // host couldn't be asked at all: that's not the file's doing.
            let failed: Arc<parking_lot::Mutex<HashSet<ThumbKey>>> = Arc::default();
            // One at a time: the host makes them one by one anyway.
            Loader::new("video-thumbnail", 1, move |key: &MediaKey| {
                let thumb_key = key.thumb_key();
                let thumb = if failed.lock().contains(&thumb_key) {
                    None
                } else {
                    let mut unavailable = false;
                    let made = load_shown_dressed(key, &*shell, || {
                        let picture = shell
                            .video_thumbnail(&key.path, windows_thumbnail_size(key.px))
                            .unwrap_or_else(|_| {
                                unavailable = true;
                                None
                            });
                        fit_thumbnail(picture, key.px)
                    });
                    if unavailable {
                        let _ = tx.send(MediaEvent::Unavailable(key.clone()));
                        return;
                    }
                    if made.is_none() {
                        failed.lock().insert(thumb_key);
                    }
                    made
                };
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        let pdfs = {
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            // Rendered in the thumbnail host, like videos: a damaged file can stall or crash the
            // renderer, and the host is ended after a timeout. A failed or unsupported file
            // (encrypted, damaged) stays a type icon: the store remembers the `None`. A host that
            // can't be asked at all says nothing about the file, so nothing is remembered.
            Loader::new("pdf-thumbnail", 2, move |key: &MediaKey| {
                let mut unavailable = false;
                let thumb = load_shown(key, || {
                    shell
                        .pdf_thumbnail(&key.path, key.px.max(1))
                        .unwrap_or_else(|_| {
                            unavailable = true;
                            None
                        })
                });
                if unavailable {
                    let _ = tx.send(MediaEvent::Unavailable(key.clone()));
                    return;
                }
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        let shells = {
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            // Like videos: made in a host process (a program's handler may hang or crash), and a
            // file it had none for isn't asked again this run.
            let failed: Arc<parking_lot::Mutex<HashSet<ThumbKey>>> = Arc::default();
            Loader::new("shell-thumbnail", 1, move |key: &MediaKey| {
                let thumb_key = key.thumb_key();
                let thumb = if failed.lock().contains(&thumb_key) {
                    None
                } else {
                    let mut unavailable = false;
                    let made = load_shown_dressed(key, &*shell, || {
                        let picture = shell
                            .shell_thumbnail(&key.path, windows_thumbnail_size(key.px))
                            .unwrap_or_else(|_| {
                                unavailable = true;
                                None
                            });
                        fit_thumbnail(picture, key.px)
                    });
                    if unavailable {
                        let _ = tx.send(MediaEvent::Unavailable(key.clone()));
                        return;
                    }
                    if made.is_none() {
                        failed.lock().insert(thumb_key);
                    }
                    made
                };
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        thumb_cache().count_in_background();
        let task = cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv_async().await {
                if this.update(cx, |this, cx| this.handle(event, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            services,
            cache: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            thumbs,
            icons,
            videos,
            pdfs,
            shells,
            last_wanted: Vec::new(),
            main_wanted: Vec::new(),
            side_wanted: Vec::new(),
            local_disk: HashMap::new(),
            local_pending: HashSet::new(),
            tx,
            _task: task,
        }
    }

    fn handle(&mut self, event: MediaEvent, cx: &mut Context<Self>) {
        match event {
            MediaEvent::Loaded(key, thumb) => {
                // Tell the queue the result was taken (it's redone only if evicted and requested
                // again).
                match key.kind {
                    MediaKind::Thumbnail => self.thumbs.acknowledge(&key),
                    MediaKind::SystemIcon => self.icons.acknowledge(&key),
                    MediaKind::Video => self.videos.acknowledge(&key),
                    MediaKind::Pdf => self.pdfs.acknowledge(&key),
                    MediaKind::Shell => self.shells.acknowledge(&key),
                }
                self.insert(key, thumb);
                self.evict(cx);
            }
            MediaEvent::Unavailable(key) => {
                match key.kind {
                    MediaKind::Pdf => self.pdfs.acknowledge(&key),
                    MediaKind::Shell => self.shells.acknowledge(&key),
                    _ => self.videos.acknowledge(&key),
                }
                // Asked again with the next change of what's wanted.
                self.last_wanted.clear();
            }
            MediaEvent::LocalDisk(root, local) => {
                self.local_pending.remove(&root);
                self.local_disk.insert(root, local);
            }
        }
        cx.notify();
    }

    fn insert(&mut self, key: MediaKey, thumb: Option<Thumbnail>) {
        let size = thumb.as_ref().map_or(0, |t| t.rgba.len());
        let image = thumb.and_then(to_render_image);
        if self.cache.insert(key.clone(), image).is_none() {
            self.order.push_back(key);
            self.bytes += size;
        }
    }

    /// Frees the least recently used decoded images over the budget, except the wanted ones.
    fn evict(&mut self, cx: &mut App) {
        if self.bytes <= CACHE_BUDGET {
            return;
        }
        let wanted: HashSet<&MediaKey> = self.last_wanted.iter().collect();
        let mut kept = VecDeque::new();
        while self.bytes > CACHE_BUDGET {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if wanted.contains(&key) {
                kept.push_back(key);
                continue;
            }
            if let Some(Some(image)) = self.cache.remove(&key) {
                self.bytes = self.bytes.saturating_sub(image_bytes(&image));
                // Remove from every window's GPU atlas; dropping the reference alone leaves the
                // texture in video memory.
                crate::media::drop_image_later(image, cx);
            }
        }
        // Still on screen: back at the old end, in the same order.
        while let Some(key) = kept.pop_back() {
            self.order.push_front(key);
        }
    }

    /// Loaded thumbnails and icons (for the benchmark report).
    pub(crate) fn loaded_count(&self) -> usize {
        self.cache.values().filter(|v| v.is_some()).count()
    }

    /// Loaded entries (tests).
    #[cfg(test)]
    pub(crate) fn loaded(&self) -> Vec<(PathBuf, MediaKind)> {
        let mut v: Vec<_> = self
            .cache
            .iter()
            .filter(|(_, img)| img.is_some())
            .map(|(k, _)| (k.path.clone(), k.kind))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Frees every decoded image and forgets what was wanted, like scrolling far away and back.
    /// Used when the last window closes, and by tests.
    pub(crate) fn drop_decoded(&mut self, cx: &mut App) {
        for (_, image) in self.cache.drain() {
            if let Some(image) = image {
                crate::media::drop_image_later(image, cx);
            }
        }
        self.cache.shrink_to_fit();
        self.order = VecDeque::new();
        self.bytes = 0;
        self.main_wanted = Vec::new();
        self.side_wanted = Vec::new();
        self.last_wanted = Vec::new();
    }

    /// Decoded bytes held (tests).
    #[cfg(test)]
    pub(crate) const fn decoded_bytes(&self) -> usize {
        self.bytes
    }

    /// With no window open: frees decoded images and the in-memory compressed thumbnails. The
    /// disk cache stays, so the next window gets its thumbnails back without decoding again.
    pub(crate) fn release_all(cx: &mut App) {
        if let Some(store) = cx.try_global::<GlobalMedia>().map(|g| g.0.clone()) {
            store.update(cx, |store, cx| store.drop_decoded(cx));
        }
        thumb_cache().release_memory();
    }

    /// Loaded image (`None` if failed or not loaded yet).
    pub(crate) fn get(&self, key: &MediaKey) -> Option<Arc<RenderImage>> {
        self.cache.get(key).cloned().flatten()
    }

    /// Like [`Self::get`], but while a thumbnail isn't loaded at this size yet, the same file's
    /// thumbnail at the closest other size (after an icon size change the grid keeps its pictures
    /// instead of blinking to type icons).
    pub(crate) fn get_or_nearby(&self, key: &MediaKey) -> Option<Arc<RenderImage>> {
        if let Some(found) = self.cache.get(key) {
            return found.clone();
        }
        if !key.kind.is_picture() {
            return None;
        }
        let mut others: Vec<u32> = SOURCE_SIZES.into_iter().filter(|&s| s != key.px).collect();
        others.sort_by_key(|&s| s.abs_diff(key.px));
        let mut probe = key.clone();
        others.into_iter().find_map(|px| {
            probe.px = px;
            self.cache.get(&probe).cloned().flatten()
        })
    }

    /// Whether this folder can get thumbnails and system icons. The first time a drive is seen this
    /// returns false, and a redraw follows once the background check finishes (drives are never
    /// probed on the UI thread).
    pub(crate) fn media_allowed(&mut self, dir: &Path) -> bool {
        let Some(root) = drive_root(dir) else {
            return false;
        };
        if let Some(&local) = self.local_disk.get(&root) {
            return local;
        }
        if self.local_pending.insert(root.clone()) {
            let shell = Arc::clone(&self.services.shell);
            let tx = self.tx.clone();
            let spawned = std::thread::Builder::new()
                .name("local-disk".into())
                .spawn(move || {
                    let local = shell.is_local_disk(&root);
                    let _ = tx.send(MediaEvent::LocalDisk(root, local));
                });
            if let Err(err) = spawned {
                log::error!("cannot spawn thread: {err}");
            }
        }
        false
    }

    /// Already probed and known to be a network location (thumbnails there load only with "Show
    /// thumbnails on network locations" on). Still-probing locations count as not remote (redraws
    /// when done).
    pub(crate) fn known_remote(&mut self, dir: &Path) -> bool {
        match drive_root(dir) {
            // Drive letter: probed and not local (mapped network drive)
            Some(root) => self.local_disk.get(&root) == Some(&false),
            // \\server\share is always remote
            None => matches!(
                dir.components().next(),
                Some(Component::Prefix(p))
                    if matches!(p.kind(), std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..))
            ),
        }
    }

    /// Items the main list needs now (in priority order). Already cached ones are skipped; ones
    /// with a compressed copy in memory are decoded right away while that stays within a few
    /// milliseconds, so scrolling back shows them in the same frame.
    pub(crate) fn want(&mut self, keys: Vec<MediaKey>, cx: &mut Context<Self>) {
        if keys == self.main_wanted {
            return;
        }
        let start = Instant::now();
        let mut decoded = false;
        for key in &keys {
            if start.elapsed() > SYNC_DECODE {
                break;
            }
            if !key.kind.is_picture() || self.cache.contains_key(key) {
                continue;
            }
            if let Some(thumb) = thumb_cache()
                .in_memory(&key.shown_key())
                .and_then(|bytes| arke_core::thumb_cache::decode(&bytes))
            {
                self.insert(key.clone(), Some(thumb));
                decoded = true;
            }
        }
        self.main_wanted = keys;
        self.apply_wanted();
        // Not now: this runs while a window draws, and `drop_image` skips the window being
        // updated, so its GPU atlas would keep every freed thumbnail.
        if decoded {
            let this = cx.entity();
            cx.defer(move |cx| this.update(cx, |this, cx| this.evict(cx)));
        }
    }

    /// Items for the side column: queued after the main list and never cancel it.
    pub(crate) fn want_side(&mut self, keys: Vec<MediaKey>) {
        if keys == self.side_wanted {
            return;
        }
        self.side_wanted = keys;
        self.apply_wanted();
    }

    fn apply_wanted(&mut self) {
        let keys: Vec<MediaKey> = self
            .main_wanted
            .iter()
            .chain(self.side_wanted.iter())
            .cloned()
            .collect();
        if keys == self.last_wanted {
            return;
        }
        let (mut thumbs, mut icons, mut videos, mut pdfs, mut shells) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for key in &keys {
            if self.cache.contains_key(key) {
                continue;
            }
            match key.kind {
                MediaKind::Thumbnail => thumbs.push(key.clone()),
                MediaKind::SystemIcon => icons.push(key.clone()),
                MediaKind::Video => videos.push(key.clone()),
                MediaKind::Pdf => pdfs.push(key.clone()),
                MediaKind::Shell => shells.push(key.clone()),
            }
        }
        self.thumbs.set_wanted(thumbs);
        self.icons.set_wanted(icons);
        self.videos.set_wanted(videos);
        self.pdfs.set_wanted(pdfs);
        self.shells.set_wanted(shells);
        // Move used entries to the recent end so visible thumbnails aren't evicted.
        for key in &keys {
            if self.cache.get(key).is_some_and(Option::is_some)
                && let Some(pos) = self.order.iter().position(|k| k == key)
                && let Some(k) = self.order.remove(pos)
            {
                self.order.push_back(k);
            }
        }
        self.last_wanted = keys;
    }
}

fn image_bytes(image: &RenderImage) -> usize {
    let size = image.size(0);
    (size.width.0 as usize) * (size.height.0 as usize) * 4
}

/// Frees `image` from every window's GPU atlas once the update under way is done. GPUI leaves out
/// the window it is updating, and nearly everything runs inside one (rendering, key and mouse
/// handlers), so dropping it right away kept that window's copy in video memory: the preview pane
/// kept every picture it had shown, about 7 MB each.
pub(crate) fn drop_image_later(image: Arc<RenderImage>, cx: &mut App) {
    cx.defer(move |cx| cx.drop_image(image, None));
}

#[cfg(test)]
mod dark_mono_tests {
    use super::{MenuIcon, is_dark_mono};
    use gpui::RenderImage;
    use std::sync::Arc;

    /// BGRA pixels from (b, g, r, a) tuples.
    fn px(list: &[[u8; 4]]) -> Vec<u8> {
        list.concat()
    }

    #[test]
    fn dark_gray_glyph_is_mono() {
        assert!(is_dark_mono(&px(&[
            [20, 20, 20, 255],
            [30, 30, 30, 255],
            [0, 0, 0, 0]
        ])));
    }

    #[test]
    fn colored_icon_is_not_mono() {
        assert!(!is_dark_mono(&px(&[
            [200, 120, 30, 255],
            [20, 20, 20, 255]
        ])));
        assert!(!is_dark_mono(&px(&[[30, 30, 90, 255]])));
    }

    #[test]
    fn gray_antialiased_edges_stay_mono() {
        assert!(is_dark_mono(&px(&[
            [10, 10, 10, 255],
            [60, 60, 60, 128],
            [90, 90, 90, 40],
            [0, 0, 0, 0],
        ])));
    }

    #[test]
    fn empty_or_transparent_is_not_mono() {
        assert!(!is_dark_mono(&[]));
        assert!(!is_dark_mono(&px(&[[0, 0, 0, 0], [5, 5, 5, 0]])));
    }

    #[test]
    fn light_gray_glyph_is_not_mono() {
        assert!(!is_dark_mono(&px(&[[220, 220, 220, 255]])));
    }

    #[test]
    fn twin_keeps_alpha_and_changes_color() {
        let buffer =
            image::RgbaImage::from_raw(2, 1, px(&[[10, 10, 10, 255], [0, 0, 0, 0]])).unwrap();
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let icon = MenuIcon::new(image);
        let twin = icon.light_on_dark.as_ref().expect("dark glyph gets a twin");
        let bytes = twin.as_bytes(0).unwrap();
        assert_eq!([bytes[3], bytes[7]], [255, 0]);
        assert!(bytes[0] > 100);
        // The original is untouched.
        assert_eq!(icon.original().as_bytes(0).unwrap()[0], 10);
    }
}

#[cfg(test)]
mod fit_tests {
    use super::{MIN_FIT, Thumbnail, fit_thumbnail};

    fn thumb(width: u32, height: u32) -> Thumbnail {
        Thumbnail {
            width,
            height,
            rgba: vec![200; (width * height * 4) as usize],
        }
    }

    /// Thumbnails are scaled to the exact size they are drawn at, keeping their shape; never up.
    #[test]
    fn thumbnails_are_fitted_to_the_drawn_size() {
        let fitted = fit_thumbnail(Some(thumb(180, 256)), 88).unwrap();
        assert_eq!((fitted.width, fitted.height), (62, 88));
        assert_eq!(fitted.rgba.len(), 62 * 88 * 4);
        let wide = fit_thumbnail(Some(thumb(256, 128)), 132).unwrap();
        assert_eq!((wide.width, wide.height), (132, 66));
        let small = fit_thumbnail(Some(thumb(40, 30)), 88).unwrap();
        assert_eq!((small.width, small.height), (40, 30), "never enlarged");
        let unfitted = fit_thumbnail(Some(thumb(96, 96)), 0).unwrap();
        assert_eq!((unfitted.width, unfitted.height), (96, 96));
        assert!(fit_thumbnail(None, 88).is_none());
        const { assert!(MIN_FIT > super::SYSTEM_ICON_SIZE) };
    }
}
