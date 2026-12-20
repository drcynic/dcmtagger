use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;

use ratatui::layout::Rect;

use crate::dicom::DicomData;
use crate::kitty_image::{self, ImageKey, ImageView, KittyImage, PixelSource, RgbImage, UploadBuffers};

pub const THUMB_MAX_PX: u32 = 256;
pub const THUMB_CACHE_BYTES: usize = 64 << 20;
pub const MAX_UPLOADED_THUMBS: usize = 128;
pub const THUMB_WORKERS: usize = 2;
pub const THUMB_MAX_FILE_BYTES: u64 = 256 << 20;
/// Terminal image ids of thumbnails start here; the main image uses id 100.
pub const THUMB_ID_BASE: u32 = 1000;
const THUMB_PLACEMENT_ID: u32 = 1;

/// A decoded thumbnail or the reason why there is none.
pub type Thumb = Result<Arc<RgbImage>, String>;

/// The series below a node with several series, shown as a thumbnail grid.
#[derive(Debug, PartialEq)]
pub struct GridTarget {
    pub title: String,
    pub series: Vec<GridSeries>,
}

#[derive(Debug, PartialEq)]
pub struct GridSeries {
    /// The middle image of the series; `None` for a series without pixel data (e.g. SR).
    pub image: Option<ImageKey>,
    pub label: String,
    pub files: Vec<String>,
}

/// Thumbnail cache, background worker and terminal uploads. Every invalidation increments `epoch`, so results of jobs
/// started before it are discarded.
#[derive(Debug, Default)]
pub struct Thumbnails {
    pub cache: ThumbnailCache,
    pub worker: ThumbnailWorker,
    pub uploaded: UploadedThumbs,
    epoch: u64,
    /// Keys of the last request and the epoch it was made in.
    requested: Option<(u64, HashSet<ImageKey>)>,
    /// Set once `App::run` started; prefetching is queued for every epoch and data generation (`prefetched`).
    pub prefetch_enabled: bool,
    prefetched: Option<(u64, u64)>,
}

impl Thumbnails {
    /// Drops the thumbnails of `files` (decoded and uploaded).
    pub fn invalidate_files(&mut self, files: &HashSet<&str>) {
        self.cache.invalidate_files(files);
        self.uploaded.remove_files(files);
        self.epoch += 1;
        self.requested = None;
    }

    pub fn invalidate_all(&mut self) {
        self.cache.clear();
        self.uploaded.remove_all();
        self.epoch += 1;
        self.requested = None;
    }

    /// Stores the finished thumbnails of the current epoch; `true` if there were any. Prefetched thumbnails never
    /// evict others: the first one that does not fit stops prefetching.
    pub fn receive(&mut self) -> bool {
        let mut received = false;
        for result in self.worker.try_receive() {
            if result.epoch != self.epoch {
                continue;
            }
            if result.prefetch {
                if self.cache.peek(&result.key).is_some() {
                    continue;
                }
                if !self.cache.insert_if_room(result.key, result.thumb) {
                    self.worker.clear_prefetch();
                    continue;
                }
            } else {
                self.cache.insert(result.key, result.thumb);
            }
            received = true;
        }
        received
    }

    /// Decoded (or failed) or uploaded.
    pub fn is_available(&self, key: &ImageKey) -> bool {
        self.uploaded.contains(key) || self.cache.peek(key).is_some()
    }

    /// Queues `missing` unless all of them were already requested in this epoch.
    pub fn request(&mut self, missing: Vec<ImageKey>, overlays: bool, generation: u64, data: impl FnOnce() -> DicomData) {
        if missing.is_empty()
            || self
                .requested
                .as_ref()
                .is_some_and(|(epoch, keys)| *epoch == self.epoch && missing.iter().all(|key| keys.contains(key)))
        {
            return;
        }
        self.requested = Some((self.epoch, missing.iter().cloned().collect()));
        self.worker.request(missing, self.epoch, overlays, generation, data);
    }

    /// Cancels the on-demand requests; prefetch jobs stay queued.
    pub fn cancel(&mut self) {
        self.worker.clear();
        self.requested = None;
    }

    /// `true` if prefetching is enabled and was not queued yet for the current epoch and `generation`.
    pub fn needs_prefetch(&self, generation: u64) -> bool {
        self.prefetch_enabled && self.prefetched != Some((self.epoch, generation))
    }

    /// Replaces the prefetch queue with the `keys` not available yet, limited to the free room of the cache.
    pub fn prefetch(&mut self, keys: Vec<ImageKey>, overlays: bool, generation: u64, data: impl FnOnce() -> DicomData) {
        self.prefetched = Some((self.epoch, generation));
        let keys: Vec<ImageKey> = keys.into_iter().filter(|key| !self.is_available(key)).collect();
        let room = self.cache.room();
        if keys.is_empty() || room == 0 {
            self.worker.clear_prefetch();
            return;
        }
        self.worker.prefetch(keys, room, self.epoch, overlays, generation, data);
    }

    /// Drops the prefetch queue; the next `needs_prefetch` is `true` again.
    pub fn pause_prefetch(&mut self) {
        if self.prefetched.take().is_some() {
            self.worker.clear_prefetch();
        }
    }
}

/// Decoded thumbnails, least recently used ones evicted beyond the byte budget.
#[derive(Debug)]
pub struct ThumbnailCache {
    entries: HashMap<ImageKey, (Thumb, u64)>,
    bytes: usize,
    budget: usize,
    clock: u64,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self::with_budget(THUMB_CACHE_BYTES)
    }
}

pub(crate) fn thumb_bytes(thumb: &Thumb) -> usize {
    64 + match thumb {
        Ok(rgb) => rgb.rgb.len(),
        Err(message) => message.len(),
    }
}

impl ThumbnailCache {
    pub fn with_budget(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            budget,
            clock: 0,
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Bytes that can be added without evicting.
    pub fn room(&self) -> usize {
        self.budget.saturating_sub(self.bytes)
    }

    pub fn peek(&self, key: &ImageKey) -> Option<&Thumb> {
        self.entries.get(key).map(|(thumb, _)| thumb)
    }

    pub fn get(&mut self, key: &ImageKey) -> Option<&Thumb> {
        self.clock += 1;
        let clock = self.clock;
        self.entries.get_mut(key).map(|(thumb, last_use)| {
            *last_use = clock;
            &*thumb
        })
    }

    pub fn insert(&mut self, key: ImageKey, thumb: Thumb) {
        self.clock += 1;
        self.bytes += thumb_bytes(&thumb);
        if let Some((old, _)) = self.entries.insert(key.clone(), (thumb, self.clock)) {
            self.bytes -= thumb_bytes(&old);
        }
        while self.bytes > self.budget && self.entries.len() > 1 {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(entry_key, _)| **entry_key != key)
                .min_by_key(|(_, (_, last_use))| *last_use)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }

    /// Inserts `thumb` only if that evicts nothing.
    pub fn insert_if_room(&mut self, key: ImageKey, thumb: Thumb) -> bool {
        let replaced = self.entries.get(&key).map_or(0, |(old, _)| thumb_bytes(old));
        if self.bytes - replaced + thumb_bytes(&thumb) > self.budget {
            return false;
        }
        self.insert(key, thumb);
        true
    }

    fn remove(&mut self, key: &ImageKey) {
        if let Some((thumb, _)) = self.entries.remove(key) {
            self.bytes -= thumb_bytes(&thumb);
        }
    }

    /// Drops the thumbnails of `files`.
    pub fn invalidate_files(&mut self, files: &HashSet<&str>) {
        let keys: Vec<ImageKey> = self
            .entries
            .keys()
            .filter(|key| files.contains(key.file.as_str()))
            .cloned()
            .collect();
        for key in keys {
            self.remove(&key);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

/// Reads and decodes the thumbnail of `key`; the whole dataset is dropped right after decoding.
pub fn make_thumbnail(data: &DicomData, key: &ImageKey, overlays: bool, max_file_bytes: u64) -> Thumb {
    if fs::metadata(data.file_path(&key.file)).is_ok_and(|meta| meta.len() > max_file_bytes) {
        return Err(format!("large file (> {} MiB), select the series to view", max_file_bytes >> 20));
    }
    let dataset = data.full_dataset(&key.file).map_err(|err| format!("{err:#}"))?;
    kitty_image::thumbnail(PixelSource::file(&dataset, None), key.frame, THUMB_MAX_PX, overlays).map(Arc::new)
}

#[derive(Debug)]
pub struct ThumbResult {
    pub key: ImageKey,
    pub epoch: u64,
    pub thumb: Thumb,
    pub prefetch: bool,
}

#[derive(Debug, Default)]
struct Queue {
    jobs: VecDeque<ImageKey>,
    /// Taken only while `jobs` is empty and `prefetch_room` (bytes, reduced by every prefetched thumbnail) is left.
    prefetch: VecDeque<ImageKey>,
    prefetch_room: usize,
    /// Keys taken in `epoch`; prefetch jobs for them are skipped.
    started: HashSet<ImageKey>,
    epoch: u64,
    overlays: bool,
    data: Arc<DicomData>,
    max_file_bytes: u64,
    closed: bool,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

/// Decodes thumbnails in background threads (started on the first request) from a `DicomData` snapshot. A request
/// replaces the on-demand queue, a prefetch the low-priority prefetch queue; jobs already running finish and are
/// reported. Every job uses the epoch, overlay setting and snapshot of the latest request or prefetch.
#[derive(Debug)]
pub struct ThumbnailWorker {
    shared: Shared,
    sender: mpsc::Sender<ThumbResult>,
    receiver: mpsc::Receiver<ThumbResult>,
    /// 0 processes the jobs in the calling thread (tests).
    threads: usize,
    started: bool,
    data_generation: Option<u64>,
}

impl Default for ThumbnailWorker {
    fn default() -> Self {
        Self::with_threads(THUMB_WORKERS)
    }
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        let (queue, wake) = &*self.shared;
        if let Ok(mut queue) = queue.lock() {
            queue.closed = true;
            queue.jobs.clear();
            queue.prefetch.clear();
        }
        wake.notify_all();
    }
}

impl ThumbnailWorker {
    fn with_threads(threads: usize) -> Self {
        let (sender, receiver) = mpsc::channel();
        let queue = Queue {
            max_file_bytes: THUMB_MAX_FILE_BYTES,
            ..Queue::default()
        };
        Self {
            shared: Arc::new((Mutex::new(queue), Condvar::new())),
            sender,
            receiver,
            threads,
            started: false,
            data_generation: None,
        }
    }

    #[cfg(test)]
    pub fn synchronous() -> Self {
        Self::with_threads(0)
    }

    #[cfg(test)]
    pub fn set_max_file_bytes(&mut self, bytes: u64) {
        self.shared.0.lock().unwrap().max_file_bytes = bytes;
    }

    /// Replaces the on-demand queue with `keys`; `data` is only called (and the snapshot replaced) when `generation`
    /// differs from the snapshot's.
    pub fn request(&mut self, keys: Vec<ImageKey>, epoch: u64, overlays: bool, generation: u64, data: impl FnOnce() -> DicomData) {
        self.queue(epoch, overlays, generation, data, |queue| queue.jobs = keys.into());
    }

    /// Replaces the prefetch queue with `keys`, to be decoded while no on-demand jobs wait and until about `room`
    /// bytes of thumbnails are done.
    pub fn prefetch(
        &mut self,
        keys: Vec<ImageKey>,
        room: usize,
        epoch: u64,
        overlays: bool,
        generation: u64,
        data: impl FnOnce() -> DicomData,
    ) {
        self.queue(epoch, overlays, generation, data, |queue| {
            queue.prefetch = keys.into();
            queue.prefetch_room = room;
        });
    }

    fn queue(&mut self, epoch: u64, overlays: bool, generation: u64, data: impl FnOnce() -> DicomData, fill: impl FnOnce(&mut Queue)) {
        {
            let mut queue = self.shared.0.lock().unwrap_or_else(|err| err.into_inner());
            if self.data_generation != Some(generation) {
                queue.data = Arc::new(data());
                self.data_generation = Some(generation);
            }
            if queue.epoch != epoch {
                queue.started.clear();
            }
            fill(&mut queue);
            queue.epoch = epoch;
            queue.overlays = overlays;
        }
        if self.threads == 0 {
            while let Some(job) = next_job(&self.shared, false) {
                let _ = self.sender.send(finish_job(&self.shared, job));
            }
            return;
        }
        if !self.started {
            self.started = true;
            for _ in 0..self.threads {
                let (shared, sender) = (self.shared.clone(), self.sender.clone());
                thread::spawn(move || {
                    while let Some(job) = next_job(&shared, true) {
                        if sender.send(finish_job(&shared, job)).is_err() {
                            break;
                        }
                    }
                });
            }
        }
        self.shared.1.notify_all();
    }

    pub fn clear(&mut self) {
        self.shared.0.lock().unwrap_or_else(|err| err.into_inner()).jobs.clear();
    }

    pub fn clear_prefetch(&mut self) {
        self.shared.0.lock().unwrap_or_else(|err| err.into_inner()).prefetch.clear();
    }

    pub fn try_receive(&self) -> Vec<ThumbResult> {
        self.receiver.try_iter().collect()
    }
}

struct Job {
    key: ImageKey,
    prefetch: bool,
    epoch: u64,
    overlays: bool,
    data: Arc<DicomData>,
    max_file_bytes: u64,
}

fn next_job(shared: &Shared, wait: bool) -> Option<Job> {
    let (queue, wake) = &**shared;
    let mut queue = queue.lock().unwrap_or_else(|err| err.into_inner());
    loop {
        if queue.closed {
            return None;
        }
        let job = match queue.jobs.pop_front() {
            Some(key) => Some((key, false)),
            None if queue.prefetch_room > 0 => {
                let Queue { prefetch, started, .. } = &mut *queue;
                std::iter::from_fn(|| prefetch.pop_front())
                    .find(|key| !started.contains(key))
                    .map(|key| (key, true))
            }
            None => None,
        };
        if let Some((key, prefetch)) = job {
            queue.started.insert(key.clone());
            return Some(Job {
                key,
                prefetch,
                epoch: queue.epoch,
                overlays: queue.overlays,
                data: queue.data.clone(),
                max_file_bytes: queue.max_file_bytes,
            });
        }
        if !wait {
            return None;
        }
        queue = wake.wait(queue).unwrap_or_else(|err| err.into_inner());
    }
}

fn finish_job(shared: &Shared, job: Job) -> ThumbResult {
    let thumb = make_thumbnail(&job.data, &job.key, job.overlays, job.max_file_bytes);
    if job.prefetch {
        let mut queue = shared.0.lock().unwrap_or_else(|err| err.into_inner());
        if queue.epoch == job.epoch {
            queue.prefetch_room = queue.prefetch_room.saturating_sub(thumb_bytes(&thumb));
        }
    }
    ThumbResult {
        key: job.key,
        epoch: job.epoch,
        thumb,
        prefetch: job.prefetch,
    }
}

/// Thumbnails uploaded to the terminal (ids from `THUMB_ID_BASE`), least recently used ones deleted beyond `capacity`.
#[derive(Debug)]
pub struct UploadedThumbs {
    entries: HashMap<ImageKey, (KittyImage, u64)>,
    free_ids: Vec<u32>,
    next_id: u32,
    capacity: usize,
    /// Incremented once per draw; entries used in the current draw are never evicted.
    clock: u64,
    /// Ids with a placement on screen.
    placed: Vec<u32>,
    pending_deletes: Vec<u32>,
}

impl Default for UploadedThumbs {
    fn default() -> Self {
        Self::with_capacity(MAX_UPLOADED_THUMBS)
    }
}

impl UploadedThumbs {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            free_ids: Vec::new(),
            next_id: THUMB_ID_BASE,
            capacity,
            clock: 0,
            placed: Vec::new(),
            pending_deletes: Vec::new(),
        }
    }

    pub fn contains(&self, key: &ImageKey) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.pending_deletes.is_empty()
    }

    /// Forgets the upload of `key`; its terminal image is deleted by the next `flush_deletes`.
    pub fn remove(&mut self, key: &ImageKey) {
        if let Some((image, _)) = self.entries.remove(key) {
            self.release(image.image_id());
        }
    }

    pub fn remove_files(&mut self, files: &HashSet<&str>) {
        let keys: Vec<ImageKey> = self
            .entries
            .keys()
            .filter(|key| files.contains(key.file.as_str()))
            .cloned()
            .collect();
        for key in keys {
            self.remove(&key);
        }
    }

    pub fn remove_all(&mut self) {
        let ids: Vec<u32> = self.entries.drain().map(|(_, (image, _))| image.image_id()).collect();
        for id in ids {
            self.release(id);
        }
    }

    fn release(&mut self, id: u32) {
        self.placed.retain(|&placed| placed != id);
        self.pending_deletes.push(id);
    }

    pub fn flush_deletes(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.pending_deletes.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::new();
        for id in self.pending_deletes.drain(..) {
            write!(buf, "\x1b_Ga=d,d=I,i={id}\x1b\\")?;
            self.free_ids.push(id);
        }
        out.write_all(&buf)?;
        out.flush()
    }

    /// Starts a draw: entries touched or uploaded from now on are protected from eviction until the next one.
    pub fn begin_draw(&mut self) {
        self.clock += 1;
    }

    fn touch(&mut self, key: &ImageKey) -> Option<&KittyImage> {
        let clock = self.clock;
        self.entries.get_mut(key).map(|(image, last_use)| {
            *last_use = clock;
            &*image
        })
    }

    /// Uploads `rgb` for `key`, evicting the least recently used upload if full; `false` if every upload is in use.
    pub fn upload(
        &mut self,
        key: &ImageKey,
        rgb: &RgbImage,
        compress: bool,
        buffers: &mut UploadBuffers,
        out: &mut impl Write,
    ) -> io::Result<bool> {
        if self.entries.len() >= self.capacity {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, (_, last_use))| *last_use < self.clock)
                .min_by_key(|(_, (_, last_use))| *last_use)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(oldest) => self.remove(&oldest),
                None => return Ok(false),
            }
            self.flush_deletes(out)?;
        }
        let id = self.free_ids.pop().unwrap_or_else(|| {
            self.next_id += 1;
            self.next_id - 1
        });
        let image = KittyImage::new(rgb.width, rgb.height, rgb).with_ids(id, THUMB_PLACEMENT_ID);
        let result = image.upload(rgb, compress, buffers, out);
        self.entries.insert(key.clone(), (image, self.clock));
        result.map(|_| true)
    }

    /// Places the uploaded thumbnails into their cells (one write) and hides the placements not among them.
    pub fn place(&mut self, cells: &[(ImageKey, Rect)], cell_ratio: f64, out: &mut impl Write) -> io::Result<()> {
        let mut buf = Vec::new();
        let mut placed = Vec::new();
        for (key, area) in cells {
            let Some(image) = self.touch(key) else { continue };
            image.place(&mut buf, *area, cell_ratio, ImageView::default())?;
            placed.push(image.image_id());
        }
        for &id in self.placed.iter().filter(|id| !placed.contains(id)) {
            write!(buf, "\x1b_Ga=d,d=i,i={id},p={THUMB_PLACEMENT_ID}\x1b\\")?;
        }
        self.placed = placed;
        if !buf.is_empty() {
            out.write_all(&buf)?;
            out.flush()?;
        }
        Ok(())
    }

    pub fn hide_placed(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.place(&[], 1.0, out)
    }

    pub fn delete_all(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.remove_all();
        self.placed.clear();
        self.flush_deletes(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(file: &str) -> ImageKey {
        ImageKey {
            file: file.to_string(),
            frame: 0,
        }
    }

    fn rgb(width: u32, height: u32) -> Arc<RgbImage> {
        Arc::new(RgbImage {
            width,
            height,
            rgb: vec![0; (width * height * 3) as usize],
        })
    }

    #[test]
    fn cache_evicts_least_recently_used_by_bytes() {
        let mut cache = ThumbnailCache::with_budget(3 * (64 + 300));
        cache.insert(key("a"), Ok(rgb(10, 10)));
        cache.insert(key("b"), Ok(rgb(10, 10)));
        cache.insert(key("c"), Ok(rgb(10, 10)));
        assert!(cache.get(&key("a")).is_some());
        cache.insert(key("d"), Ok(rgb(10, 10)));

        assert_eq!(cache.len(), 3);
        assert!(cache.peek(&key("b")).is_none(), "b was used least recently");
        assert!(cache.peek(&key("a")).is_some());
        assert!(cache.peek(&key("d")).is_some());
    }

    #[test]
    fn cache_invalidates_per_file() {
        let mut cache = ThumbnailCache::default();
        cache.insert(key("a"), Ok(rgb(2, 2)));
        cache.insert(
            ImageKey {
                file: "a".into(),
                frame: 3,
            },
            Err("x".into()),
        );
        cache.insert(key("b"), Ok(rgb(2, 2)));
        cache.invalidate_files(&HashSet::from(["a"]));

        assert_eq!(cache.len(), 1);
        assert!(cache.peek(&key("b")).is_some());
        assert_eq!(cache.bytes, thumb_bytes(&Ok(rgb(2, 2))));
    }

    #[test]
    fn replaced_queue_drops_stale_jobs() {
        let data = DicomData::from_datasets(true, vec![]);
        let mut worker = ThumbnailWorker::synchronous();
        {
            let mut queue = worker.shared.0.lock().unwrap();
            queue.jobs = VecDeque::from([key("stale")]);
        }
        worker.request(vec![key("x"), key("y")], 4, true, 1, || data.clone());
        let results = worker.try_receive();

        let keys: Vec<&str> = results.iter().map(|result| result.key.file.as_str()).collect();
        assert_eq!(keys, ["x", "y"]);
        assert!(results.iter().all(|result| result.epoch == 4 && result.thumb.is_err()));
    }

    #[test]
    fn snapshot_is_replaced_only_for_another_generation() {
        let mut worker = ThumbnailWorker::synchronous();
        let mut calls = 0;
        worker.request(vec![], 0, true, 1, || {
            calls += 1;
            DicomData::default()
        });
        worker.request(vec![], 0, true, 1, || {
            calls += 1;
            DicomData::default()
        });
        worker.request(vec![], 0, true, 2, || {
            calls += 1;
            DicomData::default()
        });
        assert_eq!(calls, 2);
    }

    fn upload(uploaded: &mut UploadedThumbs, file: &str) -> String {
        let mut out = Vec::new();
        uploaded
            .upload(&key(file), &rgb(1, 1), false, &mut UploadBuffers::default(), &mut out)
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn uploads_evict_the_least_recently_used_and_reuse_its_id() {
        let mut uploaded = UploadedThumbs::with_capacity(2);
        uploaded.begin_draw();
        assert!(upload(&mut uploaded, "a").contains("i=1000,"));
        assert!(upload(&mut uploaded, "b").contains("i=1001,"));
        uploaded.begin_draw();
        uploaded.place(&[(key("b"), Rect::new(0, 0, 4, 4))], 0.5, &mut Vec::new()).unwrap();
        let out = upload(&mut uploaded, "c");

        assert!(out.starts_with("\x1b_Ga=d,d=I,i=1000\x1b\\"), "{out:?}");
        assert!(out.contains("a=t,f=24,s=1,v=1,i=1000,"), "{out:?}");
        assert!(!uploaded.contains(&key("a")));
        assert!(uploaded.contains(&key("b")) && uploaded.contains(&key("c")));
    }

    #[test]
    fn uploads_in_use_by_the_current_draw_are_not_evicted() {
        let mut uploaded = UploadedThumbs::with_capacity(1);
        uploaded.begin_draw();
        upload(&mut uploaded, "a");
        let mut out = Vec::new();
        let done = uploaded
            .upload(&key("b"), &rgb(1, 1), false, &mut UploadBuffers::default(), &mut out)
            .unwrap();

        assert!(!done);
        assert!(out.is_empty());
    }

    #[test]
    fn placements_not_drawn_again_are_hidden_and_deletes_are_flushed() {
        let mut uploaded = UploadedThumbs::default();
        uploaded.begin_draw();
        upload(&mut uploaded, "a");
        upload(&mut uploaded, "b");
        let cells = [(key("a"), Rect::new(0, 0, 4, 4)), (key("b"), Rect::new(5, 0, 4, 4))];
        let mut out = Vec::new();
        uploaded.place(&cells, 0.5, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out.matches("a=p,i=1000,p=1,").count() + out.matches("a=p,i=1001,p=1,").count(),
            2,
            "{out:?}"
        );

        let mut out = Vec::new();
        uploaded.place(&cells[1..], 0.5, &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("\x1b_Ga=d,d=i,i=1000,p=1\x1b\\"));

        let mut out = Vec::new();
        uploaded.delete_all(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("a=d,d=I,i=1000") && out.contains("a=d,d=I,i=1001"), "{out:?}");
        assert!(uploaded.is_empty());
    }

    #[test]
    fn on_demand_jobs_go_first_and_started_keys_are_not_prefetched() {
        let worker = ThumbnailWorker::synchronous();
        {
            let mut queue = worker.shared.0.lock().unwrap();
            queue.jobs = VecDeque::from([key("x")]);
            queue.prefetch = VecDeque::from([key("x"), key("p"), key("q")]);
            queue.prefetch_room = usize::MAX;
        }
        let order: Vec<(String, bool)> = std::iter::from_fn(|| next_job(&worker.shared, false))
            .map(|job| (job.key.file, job.prefetch))
            .collect();
        assert_eq!(order, [("x".into(), false), ("p".into(), true), ("q".into(), true)]);
    }

    #[test]
    fn requests_and_cancels_keep_the_prefetch_queue() {
        let data = DicomData::from_datasets(true, vec![]);
        let mut thumbs = Thumbnails {
            worker: ThumbnailWorker::synchronous(),
            ..Thumbnails::default()
        };
        {
            let mut queue = thumbs.worker.shared.0.lock().unwrap();
            queue.jobs = VecDeque::from([key("stale")]);
            queue.prefetch = VecDeque::from([key("p")]);
            queue.prefetch_room = usize::MAX;
        }
        thumbs.cancel();
        assert_eq!(thumbs.worker.shared.0.lock().unwrap().prefetch.len(), 1);

        thumbs.worker.request(vec![key("x")], 0, true, 1, || data.clone());
        let results: Vec<(String, bool)> = thumbs
            .worker
            .try_receive()
            .into_iter()
            .map(|result| (result.key.file, result.prefetch))
            .collect();
        assert_eq!(results, [("x".into(), false), ("p".into(), true)]);
    }

    #[test]
    fn prefetch_stops_when_its_room_is_used() {
        let data = DicomData::from_datasets(true, vec![]);
        let mut worker = ThumbnailWorker::synchronous();
        worker.prefetch(vec![key("a"), key("b"), key("c")], 1, 0, true, 1, || data.clone());
        let results = worker.try_receive();
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(worker.shared.0.lock().unwrap().prefetch.len() == 2);
    }

    #[test]
    fn insert_if_room_never_evicts() {
        let mut cache = ThumbnailCache::with_budget(2 * (64 + 300));
        assert!(cache.insert_if_room(key("a"), Ok(rgb(10, 10))));
        assert!(cache.insert_if_room(key("b"), Ok(rgb(10, 10))));
        assert!(!cache.insert_if_room(key("c"), Ok(rgb(10, 10))));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.room(), 0);
    }
}
