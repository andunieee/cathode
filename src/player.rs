//! Plays videos with libmpv. The picture is drawn by `video`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use libmpv2::Mpv;
use rune::{NativeSurface, Pixels};

use crate::app;
use crate::cast::Session;
use crate::fetch::Entry;
use crate::video::Video;

/// A caption track of the file loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionTrack {
    pub id: i64,
    pub label: String,
}

pub struct Player {
    /// Whether the end of the current file was already reported.
    ended: Cell<bool>,
    id: RefCell<Option<String>>,
    /// Whether the picture can be drawn: without that mpv drops the video.
    ready: Cell<bool>,
    /// A file to load once it can.
    waiting: RefCell<Option<String>>,
    this: std::rc::Weak<Player>,
    /// Caption files of the file loaded, `(track, path)`, until mpv has loaded the file and
    /// they can be added.
    pending_captions: RefCell<Vec<(String, std::path::PathBuf)>>,
    /// The caption files mpv has been given for the file loaded, with their track.
    added_captions: RefCell<Vec<(String, std::path::PathBuf)>>,
    /// The languages mpv picks a caption track from, like `pt`, none for any.
    preferred_languages: RefCell<String>,
    /// Whether captions are wanted, which holds from one file to the next.
    captions: Cell<bool>,
    /// Parts of the video to jump over, `(start, end)` in seconds.
    skips: RefCell<Vec<(f64, f64)>>,
    /// Fires when the next of those parts is reached.
    skip_timer: Cell<Option<app::Timer>>,
    video: Video,
    mpv: &'static Mpv,
    /// Where the video plays instead of here.
    cast: RefCell<Option<Session>>,
}

impl Player {
    pub fn new() -> Rc<Self> {
        // mpv wants numbers to be formatted the plain way.
        // SAFETY: called on the main thread, before mpv has any of its own.
        unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) };

        let mpv = Mpv::with_initializer(|init| {
            init.set_property("vo", "libmpv")?;
            // Stay on the last frame at the end, `eof-reached` tells us when that happens.
            init.set_property("keep-open", "yes")?;
            // Subtitles are switched on from the interface.
            init.set_property("sid", "no")?;
            // Rune shows each frame as it comes, waiting for its time would only hold it back.
            init.set_property("video-timing-offset", "0")?;
            Ok(())
        })
        .expect("Error while creating MPV");
        // The thread that draws uses it until the end.
        let mpv: &'static Mpv = Box::leak(Box::new(mpv));
        let video = Video::new(mpv, || app::invoke(|| crate::ui::get().player.ready()));

        Rc::new_cyclic(|this| Self {
            this: this.clone(),
            pending_captions: RefCell::new(Vec::new()),
            added_captions: RefCell::new(Vec::new()),
            preferred_languages: RefCell::new(String::new()),
            captions: Cell::new(false),
            skips: RefCell::new(Vec::new()),
            skip_timer: Cell::new(None),
            ended: Cell::new(false),
            id: RefCell::new(None),
            ready: Cell::new(false),
            waiting: RefCell::new(None),
            video,
            mpv,
            cast: RefCell::new(None),
        })
    }

    fn ready(&self) {
        self.ready.set(true);
        if let Some(file) = self.waiting.borrow_mut().take() {
            let _ = self.mpv.command("loadfile", &[&file, "replace"]);
        }
        self.video.settle();
    }

    pub fn surface(&self) -> &NativeSurface {
        &self.video.surface
    }

    /// The picture for a window drawn without a GPU, which can't show the surface.
    pub fn pixels(&self) -> &Pixels {
        &self.video.pixels
    }

    pub fn set_plain(&self, plain: bool) {
        self.video.set_plain(plain);
    }

    /// Tells how many pixels the picture takes on screen.
    pub fn resize(&self, width: f32, height: f32) {
        self.video.resize(width, height);
    }

    /// Plays on another device from the next file on, or here again.
    pub fn set_cast(&self, session: Option<Session>) {
        let _ = self.mpv.command("stop", &[]);
        self.video.settle();
        if let Some(before) = self.cast.replace(session) {
            before.end();
        }
    }

    /// The device the video plays on: its session, its name and whether it is connected yet.
    pub fn cast(&self) -> Option<(u64, String, bool)> {
        self.cast
            .borrow()
            .as_ref()
            .map(|cast| (cast.id, cast.name.clone(), cast.is_connected()))
    }

    pub fn is_casting(&self) -> bool {
        self.cast.borrow().is_some()
    }

    /// Stops drawing, before the app closes.
    pub fn shut_down(&self) {
        self.set_cast(None);
        let _ = self.mpv.command("stop", &[]);
        self.video.shut_down();
    }

    /// Id of the video loaded last.
    pub fn id(&self) -> Option<String> {
        self.id.borrow().clone()
    }

    /// Replaces the current file and starts playback.
    pub fn load(&self, entry: &Entry, file: &str) {
        *self.id.borrow_mut() = Some(entry.id.clone());
        self.ended.set(false);
        self.video.settle();
        self.skips.borrow_mut().clear();
        self.cancel_skip();
        self.added_captions.borrow_mut().clear();
        if let Some(cast) = &*self.cast.borrow() {
            self.pending_captions.borrow_mut().clear();
            let languages = self.preferred_languages.borrow();
            let captions = self.captions.get().then_some(&**languages);
            let speed = self.mpv.get_property("speed").unwrap_or(1.0);
            if let Err(error) = cast.load(entry, std::path::Path::new(file), captions, speed) {
                let id = cast.id;
                app::invoke(move || crate::nav::cast_ended(id, &error));
            }
            return;
        }
        *self.pending_captions.borrow_mut() =
            crate::cache::caption_files(std::path::Path::new(file));
        self.apply_captions();
        if self.ready.get() {
            *self.waiting.borrow_mut() = None;
            let _ = self.mpv.command("loadfile", &[file, "replace"]);
        } else {
            *self.waiting.borrow_mut() = Some(file.to_string());
        }
        self.set_paused(false);
    }

    /// Unloads the file, nothing is loaded afterwards.
    pub fn stop(&self) {
        *self.id.borrow_mut() = None;
        self.ended.set(false);
        *self.waiting.borrow_mut() = None;
        self.pending_captions.borrow_mut().clear();
        self.added_captions.borrow_mut().clear();
        self.skips.borrow_mut().clear();
        self.cancel_skip();
        if let Some(cast) = &*self.cast.borrow() {
            cast.unload();
        }
        let _ = self.mpv.command("stop", &[]);
        // mpv unloads the file after this returns, and nothing redraws while paused: keep drawing
        // until the last frame is gone.
        self.video.settle();
    }

    pub fn set_paused(&self, paused: bool) {
        if let Some(cast) = &*self.cast.borrow() {
            cast.set_paused(paused);
        } else {
            let _ = self.mpv.set_property("pause", paused);
        }
        self.schedule_skip(self.position());
    }

    pub fn is_paused(&self) -> bool {
        if let Some(cast) = &*self.cast.borrow() {
            return cast.is_paused();
        }
        self.mpv.get_property::<bool>("pause").unwrap_or(true)
    }

    /// Playback speed, 1.0 is the normal one.
    pub fn set_speed(&self, speed: f64) {
        let _ = self.mpv.set_property("speed", speed);
        if let Some(cast) = &*self.cast.borrow() {
            cast.set_speed(speed);
        }
        self.schedule_skip(self.position());
    }

    /// Volume from 0 to 100.
    pub fn set_volume(&self, volume: f64) {
        if let Some(cast) = &*self.cast.borrow() {
            cast.set_volume(volume / 100.0);
            return;
        }
        let _ = self.mpv.set_property("volume", volume);
    }

    pub fn is_muted(&self) -> bool {
        if let Some(cast) = &*self.cast.borrow() {
            return cast.is_muted();
        }
        self.mpv.get_property::<bool>("mute").unwrap_or(false)
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(cast) = &*self.cast.borrow() {
            cast.set_muted(muted);
            return;
        }
        let _ = self.mpv.set_property("mute", muted);
    }

    /// Lets the file loaded have a caption file that turned up, it is added once mpv has
    /// loaded the file. Does nothing for a file that was added already.
    pub fn queue_caption(&self, track: String, path: std::path::PathBuf) {
        // A Chromecast is given its tracks along with the video.
        if self.is_casting() {
            return;
        }
        let known = self
            .added_captions
            .borrow()
            .iter()
            .any(|(_, added)| *added == path)
            || self
                .pending_captions
                .borrow()
                .iter()
                .any(|(_, pending)| *pending == path);
        if !known {
            self.pending_captions.borrow_mut().push((track, path));
        }
    }

    /// Hands the caption files to mpv once it has loaded the file, they can't be added before.
    pub fn add_pending_captions(&self) {
        if self.pending_captions.borrow().is_empty() || self.duration() <= 0.0 {
            return;
        }
        let files = std::mem::take(&mut *self.pending_captions.borrow_mut());
        for (language, path) in files {
            self.added_captions
                .borrow_mut()
                .push((language.clone(), path.clone()));
            // "cached" adds the track without selecting it. The language is the plain one, like
            // `pt` for `pt-orig`, so that it matches what is preferred.
            let plain = language.split('-').next().unwrap_or(&language);
            let _ = self.mpv.command(
                "sub-add",
                &[
                    &path.to_string_lossy(),
                    "cached",
                    &crate::format::language_name(&language),
                    plain,
                ],
            );
        }
        self.apply_captions();
        let (tracks, selected) = self.caption_tracks();
        crate::log::info!(
            "captions: preferred {:?}, tracks {:?}, shown {selected:?}",
            self.preferred_languages.borrow(),
            tracks
                .iter()
                .map(|t| (t.id, t.label.as_str()))
                .collect::<Vec<_>>()
        );
        // With no language to go by, any track is better than none.
        if self.captions.get()
            && self.preferred_languages.borrow().is_empty()
            && let (tracks, None) = self.caption_tracks()
            && let Some(track) = tracks.first()
        {
            let _ = self.mpv.set_property("sid", track.id);
        }
    }

    /// Turns captions on or off for this file and the next ones. On picks the track of the
    /// preferred languages, `languages` being a list like `en,fr`.
    pub fn set_captions(&self, wanted: bool, languages: &str) {
        self.captions.set(wanted);
        *self.preferred_languages.borrow_mut() = languages.to_string();
        let _ = self.mpv.set_property("slang", languages);
        self.apply_captions();
    }

    fn apply_captions(&self) {
        if let Some(cast) = &*self.cast.borrow() {
            let languages = self.preferred_languages.borrow();
            cast.choose_captions(self.captions.get().then_some(&**languages));
            return;
        }
        // Going through "no" makes mpv choose again, as the preferred languages may have changed.
        let _ = self.mpv.set_property("sid", "no");
        if self.captions.get() {
            let _ = self.mpv.set_property("sid", "auto");
        }
    }

    /// Shows this track, or the next file starts with the automatic choice again.
    pub fn select_caption(&self, id: i64) {
        if let Some(cast) = &*self.cast.borrow() {
            cast.select_caption(Some(id));
            return;
        }
        let _ = self.mpv.set_property("sid", id);
        self.video.settle();
    }

    /// The caption tracks of the file, and the id of the one shown.
    pub fn caption_tracks(&self) -> (Vec<CaptionTrack>, Option<i64>) {
        if let Some(cast) = &*self.cast.borrow() {
            return cast.captions();
        }
        let count = self
            .mpv
            .get_property::<i64>("track-list/count")
            .unwrap_or(0);
        let mut tracks = Vec::new();
        let mut selected = None;
        for index in 0..count {
            let property = |name: &str| {
                self.mpv
                    .get_property::<String>(&format!("track-list/{index}/{name}"))
                    .ok()
            };
            if property("type").as_deref() != Some("sub") {
                continue;
            }
            let Ok(id) = self
                .mpv
                .get_property::<i64>(&format!("track-list/{index}/id"))
            else {
                continue;
            };
            let label = property("title")
                .or_else(|| property("lang"))
                .unwrap_or_else(|| format!("Track {id}"));
            if self
                .mpv
                .get_property::<bool>(&format!("track-list/{index}/selected"))
                .unwrap_or(false)
            {
                selected = Some(id);
            }
            tracks.push(CaptionTrack { id, label });
        }
        (tracks, selected)
    }

    /// Moves one frame, which leaves the video paused.
    pub fn step_frame(&self, forward: bool) {
        if self.is_casting() {
            self.set_paused(true);
            return;
        }
        let _ = self.mpv.command(
            if forward {
                "frame-step"
            } else {
                "frame-back-step"
            },
            &[],
        );
        self.video.settle();
        self.cancel_skip();
    }

    pub fn position(&self) -> f64 {
        if let Some(cast) = &*self.cast.borrow() {
            return cast.position();
        }
        self.mpv.get_property::<f64>("time-pos").unwrap_or(0.0)
    }

    pub fn duration(&self) -> f64 {
        if let Some(cast) = &*self.cast.borrow() {
            return cast.duration();
        }
        self.mpv.get_property::<f64>("duration").unwrap_or(0.0)
    }

    pub fn seek_to(&self, seconds: f64) {
        if let Some(cast) = &*self.cast.borrow() {
            cast.seek_to(seconds);
        } else {
            let _ = self
                .mpv
                .command("seek", &[&seconds.to_string(), "absolute"]);
        }
        self.video.settle();
        // The position only catches up with a seek later, so go by where it is going.
        self.schedule_skip(seconds);
    }

    /// Sets the parts to jump over in the video loaded. Starting inside one of them plays it.
    pub fn set_skips(&self, mut skips: Vec<(f64, f64)>) {
        skips.sort_by(|a, b| a.0.total_cmp(&b.0));
        *self.skips.borrow_mut() = skips;
        // Before the first position there is one, the start of the video counts as ahead.
        let position = if self.is_casting() {
            self.position()
        } else {
            self.mpv.get_property::<f64>("time-pos").unwrap_or(-0.001)
        };
        self.schedule_skip(position);
    }

    fn cancel_skip(&self) {
        if let Some(timer) = self.skip_timer.take() {
            app::cancel(timer);
        }
    }

    /// Arranges to jump over the next skip part that starts after `position`, when the playback
    /// gets there. Nothing is scheduled while paused, resuming schedules again.
    fn schedule_skip(&self, position: f64) {
        self.cancel_skip();
        if self.is_paused() {
            return;
        }
        let next = self
            .skips
            .borrow()
            .iter()
            .find(|(start, _)| *start > position)
            .copied();
        let Some((start, end)) = next else {
            return;
        };

        let speed = match &*self.cast.borrow() {
            Some(cast) => cast.speed(),
            None => self.mpv.get_property::<f64>("speed").unwrap_or(1.0),
        }
        .max(0.01);
        let delay = std::time::Duration::from_secs_f64(((start - position) / speed).max(0.0));
        let this = self.this.clone();
        let timer = app::after(delay, move || {
            let Some(player) = this.upgrade() else {
                return;
            };
            player.skip_timer.set(None);
            let now = player.position();
            if now >= start - 0.5 && now < end {
                let duration = player.duration();
                player.seek_to(if duration > 0.0 {
                    end.min(duration)
                } else {
                    end
                });
            } else {
                // Something moved the playback in the meantime.
                player.schedule_skip(now);
            }
        });
        self.skip_timer.set(Some(timer));
    }

    /// True once, when the current file has played to its end.
    pub fn take_ended(&self) -> bool {
        let reached = match &*self.cast.borrow() {
            Some(cast) => cast.has_ended(),
            None => self
                .mpv
                .get_property::<bool>("eof-reached")
                .unwrap_or(false),
        };
        if reached && !self.ended.get() {
            self.ended.set(true);
            true
        } else {
            false
        }
    }
}
