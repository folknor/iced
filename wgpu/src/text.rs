use crate::core::alignment;
use crate::core::text::Alignment;
use crate::core::{Rectangle, Size, Transformation, Vector};
use crate::graphics::cache;
use crate::graphics::color;
use crate::graphics::text::cache::{self as text_cache, Cache as BufferCache};
use crate::graphics::text::{Editor, Paragraph, Version, font_system, to_color};
use crate::nudge;

use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::atomic::{self, AtomicU64};
use std::sync::{self, Arc};

pub use crate::graphics::Text;

const COLOR_MODE: sluggrs::ColorMode = if color::GAMMA_CORRECTION {
    sluggrs::ColorMode::Accurate
} else {
    sluggrs::ColorMode::Web
};

pub type Batch = Vec<Item>;

#[derive(Debug)]
pub enum Item {
    Group {
        transformation: Transformation,
        text: Vec<Text>,
    },
    Cached {
        transformation: Transformation,
        cache: Cache,
    },
}

/// Retained text that can be drawn on later frames without being recorded
/// again.
///
/// A cached draw is identified by its payload allocation, not by a version
/// counter: clones of one [`Cache`] can be updated independently and would
/// otherwise reach the same version with different text.
#[derive(Debug, Clone)]
pub struct Cache {
    id: Id,
    group: cache::Group,
    text: Arc<[Text]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id(u64);

impl Cache {
    pub fn new(group: cache::Group, text: Vec<Text>) -> Option<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        if text.is_empty() {
            return None;
        }

        Some(Self {
            id: Id(NEXT_ID.fetch_add(1, atomic::Ordering::Relaxed)),
            group,
            text: Arc::from(text),
        })
    }

    pub fn update(&mut self, text: Vec<Text>) {
        if self.text.is_empty() && text.is_empty() {
            return;
        }

        self.text = Arc::from(text);
    }
}

/// One drawn occurrence of a cached payload, with its own sluggrs stream.
///
/// The same cache can be drawn several times in one frame at different
/// placements; each occurrence claims its own placement so one recording
/// never overwrites another.
struct Placement {
    renderer: sluggrs::TextRenderer,
    buffer_cache: BufferCache,
    /// The payload this stream was recorded from. The weak reference keeps
    /// the allocation alive, so its address cannot be reused by another
    /// payload while this placement exists.
    payload: sync::Weak<[Text]>,
    transformation: Transformation,
    bounds: Rectangle,
    /// Number of payload sources (paragraphs, editors, raw buffers) that
    /// were alive when recorded. Sources only ever die, so an unchanged
    /// count means an unchanged set.
    live_sources: usize,
    /// The font system version the stream was recorded under. Replay skips
    /// the text cache, so this is what makes a late font load reach it.
    font_version: Version,
    /// Whether the last record succeeded. A failed record leaves the
    /// stream unusable for replay.
    valid: bool,
    /// Taken by an occurrence this frame.
    claimed: bool,
    /// Recorded or replayed into this frame, so it participates in the
    /// atlas frame and is drawn.
    ready: bool,
}

struct Upload {
    group: cache::Group,
    placements: Vec<Placement>,
}

struct Group {
    atlas: sluggrs::TextAtlas,
    /// Between `begin_frame` and `trim`.
    open: bool,
}

#[derive(Default)]
struct Storage {
    groups: FxHashMap<cache::Group, Group>,
    uploads: FxHashMap<Id, Upload>,
}

impl Storage {
    #[allow(clippy::too_many_arguments)]
    fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        viewport: &sluggrs::Viewport,
        format: wgpu::TextureFormat,
        state: &sluggrs::Cache,
        cache: &Cache,
        transformation: Transformation,
        bounds: Rectangle,
    ) -> Slot {
        if cache.text.is_empty() {
            return Slot::Skipped;
        }

        let group_count = self.groups.len();

        let group = self.groups.entry(cache.group).or_insert_with(|| {
            log::debug!(
                "New text atlas: {:?} (total: {})",
                cache.group,
                group_count + 1
            );

            Group {
                atlas: sluggrs::TextAtlas::with_color_mode(
                    device, queue, state, format, COLOR_MODE,
                ),
                open: false,
            }
        });

        if !group.open {
            group.atlas.begin_frame();
            group.open = true;
        }

        let upload = self.uploads.entry(cache.id).or_insert_with(|| Upload {
            group: cache.group,
            placements: Vec::new(),
        });

        let payload = Arc::downgrade(&cache.text);
        // Held until this occurrence is replayed or recorded.
        let sources = live_sources(&cache.text);
        let live_sources = sources.len();

        // Held through the replay decision and the replay itself, so a font
        // cannot load between checking the version and reusing the stream.
        let fonts = font_system().read().expect("Read font system");
        let font_version = fonts.version();

        let exact = upload.placements.iter().position(|placement| {
            !placement.claimed
                && placement.valid
                && sync::Weak::ptr_eq(&placement.payload, &payload)
                && placement.transformation == transformation
                && placement.bounds == bounds
                && placement.live_sources == live_sources
                && placement.font_version == font_version
        });

        let index = match exact {
            Some(index) => index,
            None => {
                if let Some(index) = upload
                    .placements
                    .iter()
                    .position(|placement| !placement.claimed)
                {
                    upload.placements[index].payload = payload;

                    index
                } else {
                    upload.placements.push(Placement {
                        renderer: new_renderer(&mut group.atlas, device),
                        buffer_cache: BufferCache::new(),
                        payload,
                        transformation,
                        bounds,
                        live_sources,
                        font_version,
                        valid: false,
                        claimed: false,
                        ready: false,
                    });

                    log::debug!(
                        "New text placement: {} (placements: {})",
                        cache.id.0,
                        upload.placements.len()
                    );

                    upload.placements.len() - 1
                }
            }
        };

        let placement = &mut upload.placements[index];
        placement.claimed = true;

        let replayed = exact.is_some()
            && placement
                .renderer
                .replay(&mut group.atlas, viewport)
                .is_ok();

        // Recording takes the write lock.
        drop(fonts);

        if !replayed {
            let (result, font_version) = record(
                queue,
                viewport,
                &mut placement.renderer,
                &mut group.atlas,
                &mut placement.buffer_cache,
                &cache.text,
                bounds,
                transformation,
            );

            log_prepare_error(result);

            placement.valid = result.is_ok();
            placement.transformation = transformation;
            placement.bounds = bounds;
            placement.live_sources = live_sources;
            placement.font_version = font_version;

            // Replay allocates nothing, so trimming after one would evict
            // every shaped buffer. Only trim after a record.
            placement.buffer_cache.trim();
        }

        placement.ready = replayed || placement.valid;
        drop(sources);

        if placement.ready {
            Slot::Cached {
                id: cache.id,
                placement: index,
            }
        } else {
            Slot::Skipped
        }
    }

    fn finish(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        for (key, group) in &mut self.groups {
            if !group.open {
                continue;
            }

            group.atlas.finish_frame(
                device,
                queue,
                encoder,
                self.uploads
                    .values_mut()
                    .filter(|upload| upload.group == *key)
                    .flat_map(|upload| upload.placements.iter_mut())
                    .filter(|placement| placement.ready)
                    .map(|placement| &mut placement.renderer),
            );
        }
    }

    fn get(&self, id: Id, placement: usize) -> Option<(&sluggrs::TextAtlas, &Placement)> {
        let upload = self.uploads.get(&id)?;
        let group = self.groups.get(&upload.group)?;

        Some((&group.atlas, upload.placements.get(placement)?))
    }

    fn trim(&mut self) {
        for group in self.groups.values_mut() {
            if group.open {
                group.atlas.trim();
                group.open = false;
            }
        }

        self.uploads.retain(|id, upload| {
            upload
                .placements
                .retain(|placement| placement.claimed && placement.payload.strong_count() > 0);

            for placement in &mut upload.placements {
                placement.claimed = false;
                placement.ready = false;
            }

            if upload.placements.is_empty() {
                log::debug!("Dropping text upload: {}", id.0);
            }

            !upload.placements.is_empty()
        });

        let live: FxHashSet<cache::Group> =
            self.uploads.values().map(|upload| upload.group).collect();

        self.groups.retain(|id, _| {
            let keep = live.contains(id);

            if !keep {
                log::debug!("Dropping text atlas: {id:?}");
            }

            keep
        });
    }
}

/// Where an item of a batch was prepared, consumed in the same order by
/// [`State::render`]. Only streams that recorded or replayed this frame get
/// a drawable slot.
enum Slot {
    Immediate(usize),
    Cached { id: Id, placement: usize },
    Skipped,
}

struct Immediate {
    renderer: sluggrs::TextRenderer,
    ready: bool,
}

pub struct Viewport(sluggrs::Viewport);

impl Viewport {
    pub fn update(&mut self, queue: &wgpu::Queue, resolution: Size<u32>) {
        self.0.update(
            queue,
            sluggrs::Resolution {
                width: resolution.width,
                height: resolution.height,
            },
        );
    }
}

#[derive(Clone)]
pub struct Pipeline {
    format: wgpu::TextureFormat,
    cache: sluggrs::Cache,
}

impl Pipeline {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        Pipeline {
            format,
            cache: sluggrs::Cache::new(device),
        }
    }

    pub fn create_viewport(&self, device: &wgpu::Device) -> Viewport {
        Viewport(sluggrs::Viewport::new(device, &self.cache))
    }
}

/// The text state of one renderer.
///
/// It owns every atlas it draws from, so it alone runs each atlas frame:
/// `begin_frame` on first use in [`State::prepare`], `finish_frame` in
/// [`State::finish`], and `trim` in [`State::trim`].
pub struct State {
    /// Created on the first immediate text, so renderers that only draw
    /// cached text never allocate it.
    atlas: Option<sluggrs::TextAtlas>,
    atlas_open: bool,
    renderers: Vec<Immediate>,
    prepare_layer: usize,
    slots: Vec<Slot>,
    cache: BufferCache,
    storage: Storage,
}

impl State {
    pub fn new() -> Self {
        Self {
            atlas: None,
            atlas_open: false,
            renderers: Vec::new(),
            prepare_layer: 0,
            slots: Vec::new(),
            cache: BufferCache::default(),
            storage: Storage::default(),
        }
    }

    pub fn prepare(
        &mut self,
        pipeline: &Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        viewport: &Viewport,
        batch: &Batch,
        layer_bounds: Rectangle,
        layer_transformation: Transformation,
    ) {
        for item in batch {
            let slot = match item {
                Item::Group {
                    transformation,
                    text,
                } => {
                    let atlas = self.atlas.get_or_insert_with(|| {
                        sluggrs::TextAtlas::with_color_mode(
                            device,
                            queue,
                            &pipeline.cache,
                            pipeline.format,
                            COLOR_MODE,
                        )
                    });

                    if !self.atlas_open {
                        atlas.begin_frame();
                        self.atlas_open = true;
                    }

                    if self.renderers.len() <= self.prepare_layer {
                        self.renderers.push(Immediate {
                            renderer: new_renderer(atlas, device),
                            ready: false,
                        });
                    }

                    let immediate = &mut self.renderers[self.prepare_layer];
                    // Immediate streams record every frame, so the version
                    // is only needed by cached placements.
                    let (result, _) = record(
                        queue,
                        &viewport.0,
                        &mut immediate.renderer,
                        atlas,
                        &mut self.cache,
                        text,
                        layer_bounds * layer_transformation,
                        layer_transformation * *transformation,
                    );

                    log_prepare_error(result);
                    immediate.ready = result.is_ok();

                    let slot = if immediate.ready {
                        Slot::Immediate(self.prepare_layer)
                    } else {
                        Slot::Skipped
                    };

                    self.prepare_layer += 1;

                    slot
                }
                Item::Cached {
                    transformation,
                    cache,
                } => self.storage.prepare(
                    device,
                    queue,
                    &viewport.0,
                    pipeline.format,
                    &pipeline.cache,
                    cache,
                    layer_transformation * *transformation,
                    layer_bounds * layer_transformation,
                ),
            };

            self.slots.push(slot);
        }
    }

    /// Seal every atlas opened this frame and upload its streams. Blur
    /// passes are encoded into `encoder`, so it must be the encoder the
    /// text is drawn with, or be submitted before it.
    pub fn finish(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        if self.atlas_open
            && let Some(atlas) = &mut self.atlas
        {
            atlas.finish_frame(
                device,
                queue,
                encoder,
                self.renderers
                    .iter_mut()
                    .filter(|immediate| immediate.ready)
                    .map(|immediate| &mut immediate.renderer),
            );
        }

        self.storage.finish(device, queue, encoder);
    }

    /// Draws the batch whose first slot is `start`, returning the number of
    /// slots it consumed.
    pub fn render<'a>(
        &'a self,
        viewport: &'a Viewport,
        start: usize,
        batch: &'a Batch,
        bounds: Rectangle<u32>,
        render_pass: &mut wgpu::RenderPass<'a>,
    ) -> usize {
        render_pass.set_scissor_rect(bounds.x, bounds.y, bounds.width, bounds.height);

        for index in start..start + batch.len() {
            let (atlas, renderer) = match self.slots.get(index) {
                Some(Slot::Immediate(layer)) => {
                    let Some(atlas) = &self.atlas else {
                        continue;
                    };

                    (atlas, &self.renderers[*layer].renderer)
                }
                Some(Slot::Cached { id, placement }) => {
                    let Some((atlas, placement)) = self.storage.get(*id, *placement) else {
                        continue;
                    };

                    (atlas, &placement.renderer)
                }
                Some(Slot::Skipped) | None => continue,
            };

            if let Err(error) = renderer.render(atlas, &viewport.0, render_pass) {
                // Every drawable slot recorded or replayed and was finished
                // this frame, so this is a lifecycle bug, not a
                // recoverable condition.
                log::error!("Text slot {index} failed to render: {error}");
                debug_assert!(false, "text slot {index} failed to render: {error}");
            }
        }

        batch.len()
    }

    pub fn trim(&mut self) {
        if self.atlas_open
            && let Some(atlas) = &mut self.atlas
        {
            atlas.trim();
        }

        self.atlas_open = false;

        for immediate in &mut self.renderers {
            immediate.ready = false;
        }

        self.cache.trim();
        self.storage.trim();

        self.slots.clear();
        self.prepare_layer = 0;
    }
}

fn new_renderer(atlas: &mut sluggrs::TextAtlas, device: &wgpu::Device) -> sluggrs::TextRenderer {
    sluggrs::TextRenderer::new(atlas, device, wgpu::MultisampleState::default(), None)
}

/// Strong references to a payload's weak sources, held across a replay or
/// record so the set that was counted is the set that gets drawn.
enum Source {
    Paragraph(#[allow(dead_code)] Paragraph),
    Editor(#[allow(dead_code)] Editor),
    Raw(#[allow(dead_code)] Arc<sluggrs::Buffer>),
}

fn live_sources(sections: &[Text]) -> Vec<Source> {
    sections
        .iter()
        .filter_map(|section| match section {
            Text::Paragraph { paragraph, .. } => paragraph.upgrade().map(Source::Paragraph),
            Text::Editor { editor, .. } => editor.upgrade().map(Source::Editor),
            Text::Raw { raw, .. } => raw.buffer.upgrade().map(Source::Raw),
            Text::Cached { .. } => None,
        })
        .collect()
}

fn log_prepare_error(result: Result<(), sluggrs::PrepareError>) {
    match result {
        Ok(()) => {}
        Err(sluggrs::PrepareError::AtlasFull) => {
            // If the atlas cannot grow, then all bets are off. The stream is
            // dropped from this frame rather than panicking.
            log::warn!("Text atlas is full; dropping a text stream");
        }
        Err(sluggrs::PrepareError::Decoration(error)) => {
            // We never attach decorations to a text area, so an invalid
            // decoration list cannot be produced here.
            log::error!("Invalid text decorations: {error}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record(
    queue: &wgpu::Queue,
    viewport: &sluggrs::Viewport,
    renderer: &mut sluggrs::TextRenderer,
    atlas: &mut sluggrs::TextAtlas,
    buffer_cache: &mut BufferCache,
    sections: &[Text],
    layer_bounds: Rectangle,
    layer_transformation: Transformation,
) -> (Result<(), sluggrs::PrepareError>, Version) {
    // Held through the whole record, so cache allocations and the sluggrs
    // record see the returned version. Paragraph, editor and raw buffers
    // arrive already shaped and may predate it.
    let mut fonts = font_system().write().expect("Write font system");
    let version = fonts.version();

    enum Allocation {
        Paragraph(Paragraph),
        Editor(Editor),
        Cache(text_cache::KeyHash),
        Raw(Arc<sluggrs::Buffer>),
    }

    let allocations: Vec<_> = sections
        .iter()
        .map(|section| match section {
            Text::Paragraph { paragraph, .. } => paragraph.upgrade().map(Allocation::Paragraph),
            Text::Editor { editor, .. } => editor.upgrade().map(Allocation::Editor),
            Text::Cached {
                content,
                bounds,
                size,
                line_height,
                font,
                shaping,
                wrapping,
                ellipsis,
                align_x,
                ..
            } => {
                let (key, _) = buffer_cache.allocate(
                    &mut fonts,
                    text_cache::Key {
                        content,
                        size: f32::from(*size),
                        line_height: f32::from(*line_height),
                        font: *font,
                        align_x: *align_x,
                        bounds: Size {
                            width: bounds.width,
                            height: bounds.height,
                        },
                        shaping: *shaping,
                        wrapping: *wrapping,
                        ellipsis: *ellipsis,
                    },
                );

                Some(Allocation::Cache(key))
            }
            Text::Raw { raw, .. } => raw.buffer.upgrade().map(Allocation::Raw),
        })
        .collect();

    let text_areas = sections
        .iter()
        .zip(allocations.iter())
        .filter_map(|(section, allocation)| {
            // Paragraph and cache layouts carry an identity, letting sluggrs
            // reuse their glyph runs across frames. Editors and raw buffers
            // have none and are walked on every record.
            let (buffer, layout_id, hint_factor, position, color, clip_bounds, transformation) =
                match section {
                    Text::Paragraph {
                        position,
                        color,
                        clip_bounds,
                        transformation,
                        ..
                    } => {
                        use crate::core::text::Paragraph as _;

                        let Some(Allocation::Paragraph(paragraph)) = allocation else {
                            return None;
                        };

                        (
                            paragraph.buffer(),
                            Some(paragraph.layout_id()),
                            paragraph.hint_factor(),
                            *position,
                            *color,
                            *clip_bounds,
                            *transformation,
                        )
                    }
                    Text::Editor {
                        position,
                        color,
                        clip_bounds,
                        transformation,
                        ..
                    } => {
                        use crate::core::text::Editor as _;

                        let Some(Allocation::Editor(editor)) = allocation else {
                            return None;
                        };

                        (
                            editor.buffer(),
                            None,
                            editor.hint_factor(),
                            *position,
                            *color,
                            *clip_bounds,
                            *transformation,
                        )
                    }
                    Text::Cached {
                        bounds,
                        align_x,
                        align_y,
                        color,
                        clip_bounds,
                        ..
                    } => {
                        let Some(Allocation::Cache(key)) = allocation else {
                            return None;
                        };

                        let entry = buffer_cache.get(key).expect("Get cached buffer");

                        let mut position = bounds.position();

                        position.x = match align_x {
                            Alignment::Default | Alignment::Left | Alignment::Justified => {
                                position.x
                            }
                            Alignment::Center => position.x - entry.min_bounds().width / 2.0,
                            Alignment::Right => position.x - entry.min_bounds().width,
                        };

                        position.y = match align_y {
                            alignment::Vertical::Top => position.y,
                            alignment::Vertical::Center => {
                                position.y - entry.min_bounds().height / 2.0
                            }
                            alignment::Vertical::Bottom => position.y - entry.min_bounds().height,
                        };

                        (
                            entry.buffer(),
                            Some(entry.layout_id()),
                            None,
                            position,
                            *color,
                            *clip_bounds,
                            Transformation::IDENTITY,
                        )
                    }
                    Text::Raw {
                        raw,
                        transformation,
                    } => {
                        let Some(Allocation::Raw(buffer)) = allocation else {
                            return None;
                        };

                        (
                            buffer.as_ref(),
                            None,
                            None,
                            raw.position,
                            raw.color,
                            raw.clip_bounds,
                            *transformation,
                        )
                    }
                };

            let clip_bounds = layer_bounds
                .intersection(&(clip_bounds * transformation * layer_transformation))
                .and_then(nudge::snap)?;

            let translation = Vector::new(-buffer.scroll().horizontal, 0.0);

            let mut position = (position + translation) * transformation * layer_transformation;
            let mut scale = transformation.scale_factor() * layer_transformation.scale_factor();

            if let Some(hint_factor) = hint_factor {
                let font_size = (buffer.metrics().font_size / hint_factor).round() as u32;

                position.x = position.x.round()
                    // This is a hack! Empirically and cluelessly derived
                    // It tries to nudge hinted text to improve rasterization
                    + if font_size.is_multiple_of(2) {
                        0.25
                    } else if font_size.is_multiple_of(5) {
                        -0.45 // Deliberately avoid 0.5 to circumvent erratic rounding due to floating precision errors
                    } else {
                        -0.25
                    };

                scale /= hint_factor;
            }

            let area = sluggrs::TextArea {
                buffer,
                left: position.x,
                top: position.y,
                scale,
                bounds: sluggrs::TextBounds {
                    left: clip_bounds.x as i32,
                    top: clip_bounds.y as i32,
                    right: (clip_bounds.x + clip_bounds.width) as i32,
                    bottom: (clip_bounds.y + clip_bounds.height) as i32,
                },
                default_color: to_color(color),
                decorations: &[],
            };

            // Layout ids are unique per layout, so the revision is unused.
            let identity = layout_id.map(|source_id| sluggrs::SourceIdentity {
                source_id,
                revision: 0,
            });

            Some((area, identity))
        });

    let result =
        renderer.record_with_identities(queue, fonts.raw(), atlas, viewport, text_areas, |_| 0.0);

    (result, version)
}
