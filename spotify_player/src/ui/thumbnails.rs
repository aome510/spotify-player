//! Cover images for library items (playlists, albums, artists), drawn as a grid or a list.
//!
//! Adapted from the Playlists page cover grid in m4r1vs/spotify-player (`ui/playlist_covers.rs`).
//!
//! Background workers encode each image once per thumbnail size, so scrolling never re-encodes.
//! With the Kitty protocol the terminal also receives each image once. Later frames only move
//! its text placeholders.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    num::NonZeroU16,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Weak,
    },
    time::{Duration, Instant},
};

use anyhow::Context as _;
use base64::Engine as _;
use image::{
    codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder},
    DynamicImage, ImageEncoder as _,
};
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::{Position, Rect, Size},
    style::Style,
    widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget, Widget},
    Frame,
};
use ratatui_image::{
    picker::{Picker, ProtocolType},
    protocol::kitty::Kitty,
    sliced::{SignedPosition, SlicedImage, SlicedProtocol},
    Resize,
};

use crate::{
    config,
    state::{AppData, State},
};

const ENCODE_WORKERS: usize = 2;
/// How long to wait for a requested image before asking the client for it again.
const IMAGE_REQUEST_RETRY: Duration = Duration::from_secs(10);
/// Approximate memory kept for encoded thumbnails. Kitty thumbnails count the decoded image the
/// terminal holds.
const MEMORY_BUDGET: usize = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
/// Cap on new Kitty image data sent per frame for visible thumbnails (at least one always goes
/// through). A screen of unseen thumbnails then arrives over a few frames instead of stalling one.
const TRANSMIT_BUDGET: usize = 1024 * 1024;
/// Lower cap for sending thumbnails just outside the view ahead of time, so preloading costs
/// about one image per frame and never stalls scrolling.
const PRETRANSMIT_BUDGET: usize = 256 * 1024;

/// Everything an encoded thumbnail depends on. Thumbnails encoded for another key are unusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellKey {
    size: Size,
    font_size: (u16, u16),
    protocol: ProtocolType,
}

struct Entry {
    proto: SlicedProtocol,
    kitty_id: Option<u32>,
    /// Kitty image data, until it is sent to the terminal.
    transmit: Option<String>,
    bytes: usize,
    last_used: u64,
}

struct EncodedThumbnail {
    proto: SlicedProtocol,
    transmit: Option<String>,
    /// Approximate memory held for the image, by us or (for Kitty) by the terminal.
    bytes: usize,
}

struct Job {
    generation: u64,
    url: String,
    key: CellKey,
    picker: Picker,
    kitty_id: u32,
}

struct Encoded {
    generation: u64,
    url: String,
    kitty_id: u32,
    /// `None` if the source image left the thumbnail cache before the job ran.
    result: anyhow::Result<Option<EncodedThumbnail>>,
}

struct Encoder {
    jobs: flume::Sender<Job>,
    results: flume::Receiver<Encoded>,
    /// Lets workers skip jobs queued before the thumbnail size last changed.
    generation: Arc<AtomicU64>,
}

impl Encoder {
    fn spawn(state: &Weak<State>, generation: u64) -> Self {
        let (jobs, job_rx) = flume::unbounded::<Job>();
        let (result_tx, results) = flume::unbounded();
        let generation = Arc::new(AtomicU64::new(generation));
        for _ in 0..ENCODE_WORKERS {
            let (job_rx, result_tx, state, generation) = (
                job_rx.clone(),
                result_tx.clone(),
                state.clone(),
                generation.clone(),
            );
            std::thread::spawn(move || {
                // exits once the store (and with it the job sender) is dropped
                while let Ok(job) = job_rx.recv() {
                    if job.generation != generation.load(Ordering::Relaxed) {
                        continue;
                    }
                    // the weak reference keeps workers from holding the app state alive
                    let Some(state) = state.upgrade() else { break };
                    let image = state.data.read().caches.thumbnails.get(&job.url).cloned();
                    drop(state);
                    let result = image.map(|img| encode(&job, &img)).transpose();
                    let done = Encoded {
                        generation: job.generation,
                        url: job.url,
                        kitty_id: job.kitty_id,
                        result,
                    };
                    if result_tx.send(done).is_err() {
                        break;
                    }
                }
            });
        }
        Self {
            jobs,
            results,
            generation,
        }
    }
}

/// Scale and crop `img` to fill the thumbnail cells, then encode it for the picker's protocol.
fn encode(job: &Job, img: &DynamicImage) -> anyhow::Result<EncodedThumbnail> {
    let (font_w, font_h) = job.key.font_size;
    let size = job.key.size;
    let (px_w, px_h) = (
        u32::from(size.width) * u32::from(font_w),
        u32::from(size.height) * u32::from(font_h),
    );
    // nearest-neighbour keeps pixelated images' blocks sharp
    let filter = if cfg!(feature = "pixelate") {
        image::imageops::FilterType::Nearest
    } else {
        image::imageops::FilterType::Triangle
    };
    let filled = img.resize_to_fill(px_w, px_h, filter);
    let rgba_bytes = px_w as usize * px_h as usize * 4;

    if job.key.protocol == ProtocolType::Kitty {
        let is_tmux = is_tmux();
        let transmit = kitty_transmit(&filled, size, job.kitty_id, is_tmux)?;
        // `ratatui-image` would send the image itself on first render, as raw RGBA (about 3x the
        // size of the PNG). Its protocol only draws the placeholders here: it gets a dummy image,
        // whose one-time transmit is used up by rendering once off screen.
        let dummy = DynamicImage::new_rgb8(1, 1);
        let (compress, shared_memory) = (false, false);
        let kitty = Kitty::new(dummy, size, job.kitty_id, is_tmux, compress, shared_memory)
            .context("encode kitty thumbnail")?;
        let proto = SlicedProtocol::Kitty(kitty);
        let mut scratch = Buffer::empty(Rect::new(0, 0, 1, 1));
        SlicedImage::new(&proto, SignedPosition { x: 0, y: 0 }).render(scratch.area, &mut scratch);
        // the terminal holds the decoded image
        Ok(EncodedThumbnail {
            proto,
            transmit: Some(transmit),
            bytes: rgba_bytes,
        })
    } else {
        let proto = SlicedProtocol::new_with_resize(&job.picker, filled, size, Resize::Fit(None))
            .context("encode thumbnail")?;
        Ok(EncodedThumbnail {
            proto,
            transmit: None,
            bytes: rgba_bytes,
        })
    }
}

/// Kitty command uploading `img` as a PNG with a virtual placement (`U=1`): nothing shows until
/// unicode placeholders reference `id`. The placement covers `size` cells, which iTerm2 needs
/// to draw it at all.
fn kitty_transmit(
    img: &DynamicImage,
    size: Size,
    id: u32,
    is_tmux: bool,
) -> anyhow::Result<String> {
    let rgb = img.to_rgb8();
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, PngFilter::Adaptive)
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .context("encode kitty thumbnail to PNG")?;
    let data = base64::engine::general_purpose::STANDARD.encode(&png);

    let (start, escape, end) = if is_tmux {
        ("\x1bPtmux;", "\x1b\x1b", "\x1b\\")
    } else {
        ("", "\x1b", "")
    };
    // the protocol allows at most 4096 bytes of base64 data per chunk; base64 is ASCII, so any
    // split is on a char boundary
    let n_chunks = data.len().div_ceil(4096);
    let mut out = String::with_capacity(data.len() + n_chunks * 40);
    for i in 0..n_chunks {
        let chunk = &data[i * 4096..data.len().min((i + 1) * 4096)];
        out.push_str(start);
        write!(out, "{escape}_Gq=2,")?;
        if i == 0 {
            write!(
                out,
                "a=T,U=1,f=100,t=d,i={id},c={},r={},",
                size.width, size.height
            )?;
        }
        let more = u8::from(i + 1 < n_chunks);
        write!(out, "m={more};{chunk}{escape}\\{end}")?;
    }
    Ok(out)
}

/// Same check `ratatui-image` uses to decide whether to wrap escapes for tmux passthrough.
fn is_tmux() -> bool {
    std::env::var("TERM").is_ok_and(|term| term.starts_with("tmux"))
        || std::env::var("TERM_PROGRAM").is_ok_and(|program| program == "tmux")
}

fn kitty_delete(id: u32) -> String {
    if is_tmux() {
        format!("\x1bPtmux;\x1b\x1b_Ga=d,d=I,i={id},q=2\x1b\x1b\\\x1b\\")
    } else {
        format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
    }
}

/// Encoded thumbnails, keyed by image URL. Draw with [`Self::render_grid`].
#[derive(Default)]
pub struct ThumbnailStore {
    key: Option<CellKey>,
    generation: u64,
    frame: u64,
    entries: HashMap<String, Entry>,
    pending: HashSet<String>,
    failed: HashSet<String>,
    requested_images: HashMap<String, Instant>,
    /// Kitty image data sent during the current frame.
    frame_sent_bytes: usize,
    /// Kitty image data to send to the terminal with the current frame.
    pending_transmits: String,
    pending_deletes: Vec<u32>,
    next_kitty_id: u32,
    encoder: Option<Encoder>,
    /// URLs to load into the thumbnail cache, collected by [`Self::take_image_requests`].
    image_requests: Vec<String>,
}

impl std::fmt::Debug for ThumbnailStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThumbnailStore")
            .field("key", &self.key)
            .field("entries", &self.entries.len())
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl ThumbnailStore {
    /// Drop every encoded thumbnail.
    fn clear(&mut self) {
        self.generation += 1;
        if let Some(encoder) = &self.encoder {
            encoder.generation.store(self.generation, Ordering::Relaxed);
        }
        self.pending.clear();
        self.failed.clear();
        self.pending_transmits.clear();
        // images never sent to the terminal have nothing to delete
        self.pending_deletes.extend(
            self.entries
                .drain()
                .filter(|(_, e)| e.transmit.is_none())
                .filter_map(|(_, e)| e.kitty_id),
        );
    }

    /// Start a frame: switch to the current thumbnail size and collect finished encodes.
    fn begin_frame(&mut self, state: &Arc<State>, picker: &Picker, thumbnail_size: Size) {
        self.frame += 1;
        self.frame_sent_bytes = 0;
        let font_size = picker.font_size();
        let key = CellKey {
            size: thumbnail_size,
            font_size: (font_size.width.max(1), font_size.height.max(1)),
            protocol: picker.protocol_type(),
        };
        if self.key != Some(key) {
            self.clear();
            self.key = Some(key);
        }
        if self.encoder.is_none() {
            self.next_kitty_id = rand::random::<u32>() % 0x00f0_0000 + 1;
            self.encoder = Some(Encoder::spawn(&Arc::downgrade(state), self.generation));
        }

        let Some(encoder) = &self.encoder else { return };
        while let Ok(done) = encoder.results.try_recv() {
            if done.generation != self.generation {
                continue;
            }
            self.pending.remove(&done.url);
            match done.result {
                Ok(Some(thumbnail)) => {
                    let kitty_id = matches!(thumbnail.proto, SlicedProtocol::Kitty(_))
                        .then_some(done.kitty_id);
                    self.entries.insert(
                        done.url,
                        Entry {
                            proto: thumbnail.proto,
                            kitty_id,
                            transmit: thumbnail.transmit,
                            bytes: thumbnail.bytes,
                            last_used: self.frame,
                        },
                    );
                }
                // the source image was evicted meanwhile; `request` will load it again
                Ok(None) => {}
                Err(err) => {
                    tracing::error!("Failed to encode thumbnail {}: {err:#}", done.url);
                    self.failed.insert(done.url);
                }
            }
        }
    }

    /// Make sure the thumbnail for `url` is ready or on its way. Call for visible items first,
    /// since at most `max_pending` encodes are queued at a time.
    fn request(&mut self, data: &AppData, picker: &Picker, url: &str, max_pending: usize) {
        if let Some(entry) = self.entries.get_mut(url) {
            entry.last_used = self.frame;
            return;
        }
        if self.pending.contains(url) || self.failed.contains(url) {
            return;
        }
        if !data.caches.thumbnails.contains_key(url) {
            let due = self
                .requested_images
                .get(url)
                .is_none_or(|at| at.elapsed() >= IMAGE_REQUEST_RETRY);
            if due {
                self.image_requests.push(url.to_string());
                self.requested_images
                    .insert(url.to_string(), Instant::now());
            }
            return;
        }
        if self.pending.len() >= max_pending {
            return;
        }
        let (Some(key), Some(encoder)) = (self.key, &self.encoder) else {
            return;
        };
        let job = Job {
            generation: self.generation,
            url: url.to_string(),
            key,
            picker: picker.clone(),
            kitty_id: self.next_kitty_id,
        };
        self.next_kitty_id = self.next_kitty_id.wrapping_add(1).max(1);
        if encoder.jobs.send(job).is_ok() {
            self.pending.insert(url.to_string());
        }
    }

    /// Image URLs requested since the last call, for the client to load.
    pub fn take_image_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut self.image_requests)
    }

    /// Render the thumbnail for `url` at `pos` (relative to `clip`, may be negative) into `clip`.
    /// Rows outside `clip` are skipped. Thumbnails that aren't ready yet are left blank.
    fn render(&mut self, buf: &mut Buffer, url: &str, clip: Rect, pos: SignedPosition) {
        let Some(entry) = self.entries.get_mut(url) else {
            return;
        };
        entry.last_used = self.frame;

        let height = entry.proto.size().height;
        let on_screen =
            i32::from(pos.y) < i32::from(clip.height) && i32::from(pos.y) + i32::from(height) > 0;
        if on_screen && !self.transmit(url, TRANSMIT_BUDGET) {
            return;
        }
        if let Some(entry) = self.entries.get(url) {
            SlicedImage::new(&entry.proto, pos).render(clip, buf);
        }
    }

    /// Send the thumbnail for `url` to the terminal before it scrolls into view, if this frame's
    /// budget allows. Call after rendering the visible thumbnails, which take priority.
    fn pretransmit(&mut self, url: &str) {
        self.transmit(url, PRETRANSMIT_BUDGET);
    }

    /// Queue the image data for this frame unless that exceeds `budget`. Returns whether the
    /// terminal has (or is about to receive) the image.
    fn transmit(&mut self, url: &str, budget: usize) -> bool {
        let Some(entry) = self.entries.get_mut(url) else {
            return false;
        };
        let Some(len) = entry.transmit.as_ref().map(String::len) else {
            return true;
        };
        if self.frame_sent_bytes > 0 && self.frame_sent_bytes + len > budget {
            return false;
        }
        self.frame_sent_bytes += len;
        self.pending_transmits.extend(entry.transmit.take());
        true
    }

    /// Finish a frame: evict thumbnails not used recently (keeping at least `keep`), and send the
    /// terminal this frame's Kitty images and deletions of evicted ones, via the cell at `anchor`.
    fn end_frame(&mut self, buf: &mut Buffer, anchor: Position, keep: usize) {
        let limit = MAX_ENTRIES.max(keep);
        let mut total: usize = self.entries.values().map(|e| e.bytes).sum();
        while self.entries.len() > keep && (total > MEMORY_BUDGET || self.entries.len() > limit) {
            let Some(url) = self
                .entries
                .iter()
                .filter(|(_, e)| e.last_used < self.frame)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(url, _)| url.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&url) {
                total -= entry.bytes;
                if entry.transmit.is_none() {
                    self.pending_deletes.extend(entry.kitty_id);
                }
            }
        }

        if self.pending_deletes.is_empty() && self.pending_transmits.is_empty() {
            return;
        }
        if let Some(cell) = buf.cell_mut(anchor) {
            // deletes go first in case a new image reuses an evicted id; the anchor precedes all
            // thumbnail cells, so images arrive before the placeholders showing them
            let mut symbol: String = self.pending_deletes.drain(..).map(kitty_delete).collect();
            symbol.push_str(&self.pending_transmits);
            self.pending_transmits.clear();
            symbol.push_str(cell.symbol());
            // the escapes take no space on screen; without this ratatui would compute a width
            // from their text and skip the cells after the anchor
            cell.set_symbol(&symbol)
                .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
        }
    }

    /// Render `view`'s items as a grid of tiles (image, name, detail), or as list rows in the
    /// `CoverList` view, keeping the selected item's row in view. Returns the number of items
    /// per row.
    ///
    /// The store holds thumbnails of one size at a time. Grids drawn in the same frame must
    /// share a thumbnail size, or they evict each other's thumbnails.
    pub fn render_grid(
        &mut self,
        frame: &mut Frame,
        app_state: &Arc<State>,
        data: &AppData,
        theme: &config::Theme,
        picker: &Picker,
        view: GridView,
    ) -> usize {
        let GridView {
            area: full_area,
            items,
            is_active,
            selected,
            offset: view_offset,
        } = view;
        // the last column holds the scrollbar
        let area = Rect {
            width: full_area.width.saturating_sub(1),
            ..full_area
        };
        let as_list =
            config::get_config().app_config.layout.library.view == config::LibraryView::CoverList;
        let layout = GridLayout::new(area, picker, as_list);
        let columns = layout.columns;

        // keep the selected row in view; the offset counts grid rows
        let visible_rows = usize::from(area.height / layout.item_height).max(1);
        let selected_row = selected / columns;
        let mut offset = *view_offset;
        if selected_row < offset {
            offset = selected_row;
        } else if selected_row >= offset + visible_rows {
            offset = selected_row + 1 - visible_rows;
        }
        *view_offset = offset;

        self.begin_frame(
            app_state,
            picker,
            Size::new(layout.img_cols, layout.img_rows),
        );
        let first = offset * columns;
        // one extra row shows partially at the bottom
        let shown = (visible_rows + 1) * columns;
        let buf = frame.buffer_mut();
        for (i, item) in items.iter().enumerate().skip(first).take(shown) {
            let row = u16::try_from(i / columns - offset).unwrap_or(u16::MAX);
            let col = u16::try_from(i % columns).unwrap_or(u16::MAX);
            let x = layout.left_margin + col * layout.item_width;
            let y = row.saturating_mul(layout.item_height);
            if y >= area.height {
                break;
            }
            if let Some(url) = &item.image_url {
                self.request(data, picker, url, shown);
                let pos = SignedPosition {
                    x: i16::try_from(x).unwrap_or(i16::MAX),
                    y: i16::try_from(y).unwrap_or(i16::MAX),
                };
                self.render(buf, url, area, pos);
            }

            let name_style = if i == selected {
                theme.selection(is_active)
            } else if item.is_playing {
                theme.current_playing()
            } else {
                Style::default()
            };
            let (text_x, text_y, width) = if layout.text_beside {
                let indent = layout.img_cols + 1;
                (x + indent, y, area.width.saturating_sub(x + indent))
            } else {
                (x, y + layout.img_rows, layout.img_cols)
            };
            if text_y < area.height {
                let line = Rect::new(area.x + text_x, area.y + text_y, width, 1);
                buf.set_style(line, name_style);
                buf.set_stringn(line.x, line.y, &item.name, line.width.into(), name_style);
            }
            if text_y + 1 < area.height {
                buf.set_stringn(
                    area.x + text_x,
                    area.y + text_y + 1,
                    &item.detail,
                    width.into(),
                    theme.playlist_desc(),
                );
            }
        }
        // prepare the next screen ahead of scrolling
        for item in items
            .iter()
            .skip(first + shown)
            .take(visible_rows * columns)
        {
            if let Some(url) = &item.image_url {
                self.request(data, picker, url, shown);
                self.pretransmit(url);
            }
        }
        self.end_frame(buf, area.as_position(), shown);

        let total_rows = items.len().div_ceil(columns);
        if total_rows > visible_rows {
            let mut scrollbar = ScrollbarState::new(total_rows - visible_rows + 1).position(offset);
            Scrollbar::new(ScrollbarOrientation::VerticalRight).render(
                full_area,
                buf,
                &mut scrollbar,
            );
        }
        columns
    }
}

/// Geometry of a grid of cover images, in cells.
#[derive(Clone, Copy, Debug)]
struct GridLayout {
    columns: usize,
    item_width: u16,
    img_cols: u16,
    img_rows: u16,
    item_height: u16,
    /// Offset that centres the grid horizontally.
    left_margin: u16,
    /// Name and detail go right of the image (list rows) instead of below it (grid tiles).
    text_beside: bool,
}

impl GridLayout {
    /// Fit items into `area`: list rows with a two-row cover if `as_list`, else grid tiles.
    fn new(area: Rect, picker: &Picker, as_list: bool) -> Self {
        const MAX_IMG_COLS: u16 = 16;
        const MIN_IMG_ROWS: u16 = 4;

        let font = picker.font_size();
        // columns per row of a square image
        let ratio = f32::from(font.height.max(1)) / f32::from(font.width.max(1));
        if as_list {
            let img_rows = 2;
            return Self {
                columns: 1,
                item_width: area.width,
                img_cols: ((f32::from(img_rows) * ratio).round() as u16).max(1),
                img_rows,
                item_height: img_rows,
                left_margin: 0,
                text_beside: true,
            };
        }

        // Square tiles at most `MAX_IMG_COLS` wide, and small enough that part of a second row
        // shows, which hints that the grid scrolls.
        let max_img_rows = (area.height * 2 / 3).saturating_sub(3).max(MIN_IMG_ROWS);
        let img_cols = ((f32::from(max_img_rows) * ratio).round() as u16)
            .min(MAX_IMG_COLS)
            .min(area.width.saturating_sub(2))
            .max(1);
        let img_rows = ((f32::from(img_cols) / ratio).round() as u16).max(1);
        let columns = (area.width / (img_cols + 2)).max(1);
        let item_width = area.width / columns;
        let content_width = (columns - 1) * item_width + img_cols;
        Self {
            columns: usize::from(columns),
            item_width,
            img_cols,
            img_rows,
            // image, name, detail and one blank row
            item_height: img_rows + 3,
            left_margin: area.width.saturating_sub(content_width) / 2,
            text_beside: false,
        }
    }
}

/// A grid tile's content.
pub struct GridItem {
    pub name: String,
    pub detail: String,
    pub image_url: Option<String>,
    pub is_playing: bool,
}

/// What [`ThumbnailStore::render_grid`] draws.
pub struct GridView<'a> {
    pub area: Rect,
    pub items: Vec<GridItem>,
    pub is_active: bool,
    /// Index of the selected item, within `items`.
    pub selected: usize,
    /// Scroll offset in grid rows, kept in the window's list or table state.
    pub offset: &'a mut usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise_image() -> DynamicImage {
        // incompressible enough that the PNG needs several chunks
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(96, 64, |x, y| {
            let v = (x * 7919 + y * 104_729) ^ (x * y);
            image::Rgb([v as u8, (v >> 8) as u8, (v >> 16) as u8])
        }))
    }

    #[test]
    fn grid_layout_fits_the_area_and_shows_part_of_a_second_row() {
        // halfblocks: 10x20 px cells, so a square image is twice as many columns as rows
        let picker = Picker::halfblocks();
        for (width, height) in [(118, 30), (57, 14), (20, 6), (3, 1)] {
            let layout = GridLayout::new(Rect::new(0, 0, width, height), &picker, false);
            let columns = u16::try_from(layout.columns).unwrap();
            assert!(columns >= 1 && layout.img_cols >= 1 && layout.img_rows >= 1);
            let used = layout.left_margin + (columns - 1) * layout.item_width + layout.img_cols;
            assert!(used <= width.max(1), "{width}x{height}: {layout:?}");
            if height >= 14 {
                assert!(layout.item_height < height, "{width}x{height}: {layout:?}");
            }
        }

        let list = GridLayout::new(Rect::new(0, 0, 118, 30), &picker, true);
        assert_eq!((list.columns, list.img_cols, list.img_rows), (1, 4, 2));
        assert_eq!(list.item_height, 2);
    }

    #[test]
    fn kitty_transmit_is_a_chunked_png_upload() {
        let img = noise_image();
        let transmit = kitty_transmit(&img, Size::new(8, 4), 4242, false).unwrap();

        let commands: Vec<&str> = transmit
            .split("\x1b_G")
            .skip(1)
            .map(|c| c.strip_suffix("\x1b\\").expect("command is terminated"))
            .collect();
        assert!(commands.len() > 1, "expected a chunked upload");
        let mut data = String::new();
        for (i, command) in commands.iter().enumerate() {
            let (keys, payload) = command.split_once(';').unwrap();
            let last = i + 1 == commands.len();
            let expected = match (i, last) {
                (0, _) => "q=2,a=T,U=1,f=100,t=d,i=4242,c=8,r=4,m=1",
                (_, false) => "q=2,m=1",
                (_, true) => "q=2,m=0",
            };
            assert_eq!(keys, expected, "keys of chunk {i}");
            assert!(payload.len() <= 4096, "chunk {i} is too large");
            data.push_str(payload);
        }

        let png = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap();
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
        assert_eq!(decoded.to_rgb8(), img.to_rgb8());
    }

    #[test]
    fn kitty_transmit_wraps_every_chunk_for_tmux() {
        let img = noise_image();
        let plain = kitty_transmit(&img, Size::new(8, 4), 4242, false).unwrap();
        let tmux = kitty_transmit(&img, Size::new(8, 4), 4242, true).unwrap();

        let mut wrapped = String::new();
        for command in plain.split_inclusive("\x1b\\") {
            wrapped.push_str("\x1bPtmux;");
            wrapped.push_str(&command.replace('\x1b', "\x1b\x1b"));
            wrapped.push_str("\x1b\\");
        }
        assert_eq!(tmux, wrapped);
    }

    #[test]
    fn end_frame_evicts_least_recently_used_beyond_the_entry_limit() {
        let picker = Picker::halfblocks();
        let mut store = ThumbnailStore::default();
        for i in 0..MAX_ENTRIES + 2 {
            let proto = SlicedProtocol::new_with_resize(
                &picker,
                DynamicImage::new_rgb8(4, 4),
                Size::new(2, 1),
                Resize::Fit(None),
            )
            .unwrap();
            let entry = Entry {
                proto,
                kitty_id: None,
                transmit: None,
                bytes: 0,
                last_used: i as u64,
            };
            store.entries.insert(i.to_string(), entry);
        }
        store.frame = (MAX_ENTRIES + 2) as u64;

        let mut buf = Buffer::empty(Rect::new(0, 0, 1, 1));
        store.end_frame(&mut buf, Position::new(0, 0), 0);

        assert_eq!(store.entries.len(), MAX_ENTRIES);
        assert!(!store.entries.contains_key("0") && !store.entries.contains_key("1"));
        assert!(store.entries.contains_key("2"));
    }
}
