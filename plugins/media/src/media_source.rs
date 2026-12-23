//! What is playing, through the system media controls, with change events
//! instead of polling. The caller initializes a multithreaded apartment and
//! calls every method on one thread. The WinRT handlers only call the wake
//! closure, which may run on any thread.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapBounds, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat,
    BitmapTransform, ColorManagementMode, ExifOrientationMode,
};
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    MediaPropertiesChangedEventArgs, PlaybackInfoChangedEventArgs,
    TimelinePropertiesChangedEventArgs,
};
use windows::Storage::Streams::{
    Buffer, DataReader, DataWriter, InMemoryRandomAccessStream, InputStreamOptions,
};

/// A command for the app that is playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Play,
    Pause,
    Next,
    Previous,
}

/// What the active session shows, and which of its buttons work.
pub struct State {
    pub track: Arc<Track>,
    /// Playback position and length in milliseconds. A zero duration means
    /// the session did not report a usable timeline.
    pub position_ms: u32,
    pub duration_ms: u32,
    /// The session's raw app id, such as "Spotify.exe" or a package family name.
    pub app_id: String,
    pub playing: bool,
    pub can_toggle: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

#[derive(Default)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub picture: Option<Picture>,
}

/// What the app sent as the track's thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picture {
    /// Cropped to a square: `ART` rows of RGB bytes.
    Art(Arc<[u8]>),
    /// The app's or site's logo, which browsers send while the art loads and
    /// when a site has none. Its corners are see-through; art is opaque.
    Logo,
}

/// The side of the thumbnail sent to Wisp, in pixels.
pub const ART: u32 = 64;

pub struct Media {
    manager: Manager,
    changed: Arc<dyn Fn() + Send + Sync>,
    manager_token: i64,
    /// The session the last snapshot described. Actions target only this one.
    session: Option<Session>,
    properties_token: Option<i64>,
    playback_token: Option<i64>,
    timeline_token: Option<i64>,
    properties_changed: Arc<AtomicBool>,
    track: Option<Arc<Track>>,
    /// The last thumbnail and a hash of the encoded image it came from, so play
    /// and pause do not decode it again.
    art: Option<(u64, Option<Picture>)>,
}

impl Media {
    /// `changed` runs on WinRT threads, so it must only wake the caller's loop.
    /// `snapshot` then reads the new state on the caller's thread.
    pub fn new(changed: impl Fn() + Send + Sync + 'static) -> windows::core::Result<Self> {
        let manager = Manager::RequestAsync()?.join()?;
        let changed: Arc<dyn Fn() + Send + Sync> = Arc::new(changed);
        let manager_token = manager
            .CurrentSessionChanged(&wake::<Manager, CurrentSessionChangedEventArgs>(
                changed.clone(),
            ))?;
        Ok(Self {
            manager,
            changed,
            manager_token,
            session: None,
            properties_token: None,
            playback_token: None,
            timeline_token: None,
            properties_changed: Arc::new(AtomicBool::new(true)),
            track: None,
            art: None,
        })
    }

    /// Reads the active session. `None` when nothing is active or the session is
    /// in a state other than playing or paused, so the caller hides media.
    pub fn snapshot(&mut self) -> Option<State> {
        // A session can be replaced while its metadata is being read. Read once
        // more on the replacement so the state never mixes two sessions.
        for _ in 0..2 {
            let session = match current(&self.manager) {
                Ok(Some(session)) => session,
                Ok(None) => {
                    self.follow(None);
                    return None;
                }
                // Not a "no session" answer: keep the subscriptions and try
                // again when the next event or snapshot asks.
                Err(_) => return None,
            };
            self.follow(Some(&session));
            let state = self.read(&session);
            // The manager returns the same object while it is current, so a
            // different one means the read raced a switch and is stale.
            if matches!(current(&self.manager), Ok(Some(current)) if current == session) {
                return state;
            }
        }
        None
    }

    /// Sends `action` to the session the last snapshot described. `Ok(false)` if
    /// that session is no longer current, so a click never controls a different
    /// app than the one on screen. Call `snapshot` first.
    pub fn action(&self, action: Action) -> windows::core::Result<bool> {
        let Some(session) = current(&self.manager)? else {
            return Ok(false);
        };
        if self.session.as_ref() != Some(&session) {
            return Ok(false);
        }
        let request = match action {
            Action::Play | Action::Pause => {
                let playback = session.GetPlaybackInfo()?;
                let target = action == Action::Play;
                let Some(is_playing) = playing(playback.PlaybackStatus()?) else {
                    return Ok(false);
                };
                if is_playing == target {
                    return Ok(true);
                }
                let controls = playback.Controls()?;
                let explicit = if target {
                    controls.IsPlayEnabled()?
                } else {
                    controls.IsPauseEnabled()?
                };
                if explicit && target {
                    session.TryPlayAsync()
                } else if explicit {
                    session.TryPauseAsync()
                } else if controls.IsPlayPauseToggleEnabled()? {
                    session.TryTogglePlayPauseAsync()
                } else {
                    return Ok(false);
                }
            }
            Action::Next => session.TrySkipNextAsync(),
            Action::Previous => session.TrySkipPreviousAsync(),
        }?;
        request.join()
    }

    /// Keeps the event subscriptions on the session that is current now.
    fn follow(&mut self, session: Option<&Session>) {
        let same = match (&self.session, session) {
            (None, None) => true,
            (Some(current), Some(session)) => current == session,
            _ => false,
        };
        if !same {
            self.unsubscribe();
            self.session = session.cloned();
            self.track = None;
            self.art = None;
            self.properties_changed.store(true, Ordering::Release);
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        // Retry a failed subscription on the next snapshot, but never add a
        // second handler for the same event.
        if self.properties_token.is_none() {
            let changed = self.changed.clone();
            let properties_changed = self.properties_changed.clone();
            self.properties_token = session
                .MediaPropertiesChanged(&TypedEventHandler::<
                    Session,
                    MediaPropertiesChangedEventArgs,
                >::new(move |_, _| {
                    properties_changed.store(true, Ordering::Release);
                    changed();
                    Ok(())
                }))
                .ok();
        }
        if self.playback_token.is_none() {
            self.playback_token = session
                .PlaybackInfoChanged(&wake::<Session, PlaybackInfoChangedEventArgs>(
                    self.changed.clone(),
                ))
                .ok();
        }
        if self.timeline_token.is_none() {
            self.timeline_token = session
                .TimelinePropertiesChanged(&wake::<Session, TimelinePropertiesChangedEventArgs>(
                    self.changed.clone(),
                ))
                .ok();
        }
    }

    fn read(&mut self, session: &Session) -> Option<State> {
        let playback = session.GetPlaybackInfo().ok()?;
        let playing = playing(playback.PlaybackStatus().ok()?)?;
        if self.properties_changed.swap(false, Ordering::AcqRel) || self.track.is_none() {
            if let Some(track) = read_track(session, &mut self.art) {
                self.track = Some(Arc::new(track));
            } else {
                self.properties_changed.store(true, Ordering::Release);
            }
        }
        Some(read_playback(
            session,
            playback.Controls().ok(),
            playing,
            self.track.clone().unwrap_or_default(),
        ))
    }

    fn unsubscribe(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        if let Some(token) = self.properties_token.take() {
            let _ = session.RemoveMediaPropertiesChanged(token);
        }
        if let Some(token) = self.playback_token.take() {
            let _ = session.RemovePlaybackInfoChanged(token);
        }
        if let Some(token) = self.timeline_token.take() {
            let _ = session.RemoveTimelinePropertiesChanged(token);
        }
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        self.unsubscribe();
        let _ = self.manager.RemoveCurrentSessionChanged(self.manager_token);
    }
}

/// The manager reports "no current session" as an error with `S_OK`, which is
/// an empty result rather than a failure to show the caller.
fn current(manager: &Manager) -> windows::core::Result<Option<Session>> {
    match manager.GetCurrentSession() {
        Ok(session) => Ok(Some(session)),
        Err(error) if error.code() == windows::core::HRESULT(0) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A handler that only wakes the caller, which keeps WinRT callbacks free of
/// locks and blocking work.
fn wake<TSender, TResult>(
    changed: Arc<dyn Fn() + Send + Sync>,
) -> TypedEventHandler<TSender, TResult>
where
    TSender: windows::core::RuntimeType + 'static,
    TResult: windows::core::RuntimeType + 'static,
{
    TypedEventHandler::<TSender, TResult>::new(move |_, _| {
        changed();
        Ok(())
    })
}

fn read_track(session: &Session, cache: &mut Option<(u64, Option<Picture>)>) -> Option<Track> {
    let properties = session.TryGetMediaPropertiesAsync().ok()?.join().ok()?;
    let encoded = encoded(&properties).ok();
    let key = encoded.as_deref().map_or(0, hash);
    let picture = match cache {
        Some((old, picture)) if *old == key => picture.clone(),
        _ => {
            let picture = encoded.as_deref().and_then(|bytes| decode(bytes).ok());
            *cache = Some((key, picture.clone()));
            picture
        }
    };
    Some(Track {
        title: text(properties.Title()),
        artist: text(properties.Artist()),
        album: text(properties.AlbumTitle()),
        picture,
    })
}

fn text(value: windows::core::Result<windows::core::HSTRING>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}

fn read_playback(
    session: &Session,
    controls: Option<
        windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackControls,
    >,
    playing: bool,
    track: Arc<Track>,
) -> State {
    let (position_ms, duration_ms) = session
        .GetTimelineProperties()
        .ok()
        .map(|timeline| {
            (
                timeline.StartTime().ok().map(|value| value.Duration),
                timeline.EndTime().ok().map(|value| value.Duration),
                timeline.Position().ok().map(|value| value.Duration),
            )
        })
        .and_then(|(start, end, position)| playback_timeline(start?, end?, position?))
        .unwrap_or((0, 0));
    State {
        track,
        position_ms,
        duration_ms,
        app_id: text(session.SourceAppUserModelId()),
        playing,
        can_toggle: controls.as_ref().is_some_and(|controls| {
            controls.IsPlayPauseToggleEnabled().unwrap_or(false)
                || if playing {
                    controls.IsPauseEnabled().unwrap_or(false)
                } else {
                    controls.IsPlayEnabled().unwrap_or(false)
                }
        }),
        can_next: controls
            .as_ref()
            .is_some_and(|controls| controls.IsNextEnabled().unwrap_or(false)),
        can_previous: controls
            .as_ref()
            .is_some_and(|controls| controls.IsPreviousEnabled().unwrap_or(false)),
    }
}

/// WinRT timeline values are in 100-nanosecond ticks.
const TICKS_PER_MS: i64 = 10_000;

/// Milliseconds into the timeline and its total length, clamped to the range
/// the API carries. A timeline with no length becomes `(0, 0)`.
fn playback_timeline(start: i64, end: i64, position: i64) -> Option<(u32, u32)> {
    if end <= start {
        return None;
    }
    let ms = |ticks: i128| {
        ticks
            .div_euclid(i128::from(TICKS_PER_MS))
            .clamp(0, i128::from(u32::MAX)) as u32
    };
    let elapsed = i128::from(position.clamp(start, end)) - i128::from(start);
    let duration = i128::from(end) - i128::from(start);
    Some((ms(elapsed), ms(duration)))
}

/// The largest thumbnail read, in bytes. Album art is far smaller.
const MAX_ENCODED: u32 = 8 << 20;

/// The track's thumbnail as the app encoded it, such as PNG or JPEG bytes.
fn encoded(
    properties: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
) -> windows::core::Result<Vec<u8>> {
    let stream = properties.Thumbnail()?.OpenReadAsync()?.join()?;
    let size = stream.Size()?;
    if size == 0 || size > u64::from(MAX_ENCODED) {
        return Err(windows::core::Error::empty());
    }
    let size = size as u32;
    let buffer = stream
        .ReadAsync(&Buffer::Create(size)?, size, InputStreamOptions::None)?
        .join()?;
    let mut bytes = vec![0; buffer.Length()? as usize];
    DataReader::FromBuffer(&buffer)?.ReadBytes(&mut bytes)?;
    if bytes.is_empty() {
        return Err(windows::core::Error::empty());
    }
    Ok(bytes)
}

/// FNV-1a, enough to tell one thumbnail from the next.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Decodes a thumbnail, scaled so its short side is `ART` pixels and cropped to
/// the middle square. Video thumbnails are wide; album art is square.
fn decode(bytes: &[u8]) -> windows::core::Result<Picture> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?.join()?;
    let (width, height) = (
        decoder.OrientedPixelWidth()?,
        decoder.OrientedPixelHeight()?,
    );
    // Some codecs allocate an intermediate full-resolution frame even for a
    // small output. Cap the source before requesting pixels.
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 16_777_216 {
        return Err(windows::core::Error::empty());
    }
    let short = width.min(height);
    let scaled = |side: u32| (u64::from(side) * u64::from(ART)).div_ceil(u64::from(short)) as u32;
    let (scaled_width, scaled_height) = (scaled(width).max(ART), scaled(height).max(ART));
    let transform = BitmapTransform::new()?;
    transform.SetScaledWidth(scaled_width)?;
    transform.SetScaledHeight(scaled_height)?;
    transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    transform.SetBounds(BitmapBounds {
        X: (scaled_width - ART) / 2,
        Y: (scaled_height - ART) / 2,
        Width: ART,
        Height: ART,
    })?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::ColorManageToSRgb,
        )?
        .join()?
        .DetachPixelData()?;
    if pixels.len() != (ART * ART * 4) as usize {
        return Err(windows::core::Error::empty());
    }
    if see_through_corners(&pixels, ART as usize) {
        return Ok(Picture::Logo);
    }
    Ok(Picture::Art(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[r, g, b, _]| [r, g, b])
            .collect(),
    ))
}

/// Whether all four corners of a square of `side` RGBA rows are mostly
/// transparent, as a logo's are.
fn see_through_corners(rgba: &[u8], side: usize) -> bool {
    [0, side - 1, side * (side - 1), side * side - 1]
        .iter()
        .all(|&pixel| rgba.get(pixel * 4 + 3).is_some_and(|&alpha| alpha < 128))
}

/// `Some(playing)` for the two states worth showing, `None` for closed, opened,
/// changing and stopped, which the caller hides.
fn playing(status: Status) -> Option<bool> {
    if status == Status::Playing {
        Some(true)
    } else if status == Status::Paused {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_logos_from_art() {
        let mut logo = vec![255; 4 * 4 * 4];
        for corner in [0, 3, 12, 15] {
            logo[corner * 4 + 3] = 0;
        }
        assert!(see_through_corners(&logo, 4));
        assert!(!see_through_corners(&[255; 4 * 4 * 4], 4));
    }

    #[test]
    fn shows_only_playing_and_paused() {
        assert_eq!(playing(Status::Playing), Some(true));
        assert_eq!(playing(Status::Paused), Some(false));
        for hidden in [
            Status::Closed,
            Status::Opened,
            Status::Changing,
            Status::Stopped,
        ] {
            assert_eq!(playing(hidden), None);
        }
    }

    #[test]
    fn timeline_reports_milliseconds_and_clamps_the_position() {
        let sec = 10_000_000;
        assert_eq!(
            playback_timeline(0, 50 * sec, 20 * sec),
            Some((20_000, 50_000))
        );
        assert_eq!(
            playback_timeline(10 * sec, 50 * sec, 20 * sec),
            Some((10_000, 40_000))
        );
        assert_eq!(
            playback_timeline(10 * sec, 50 * sec, 5 * sec),
            Some((0, 40_000))
        );
        assert_eq!(
            playback_timeline(10 * sec, 50 * sec, 55 * sec),
            Some((40_000, 40_000))
        );
        assert_eq!(playback_timeline(0, 0, 0), None);
        assert_eq!(playback_timeline(50, 10, 20), None);
        assert_eq!(playback_timeline(0, 9_999, 5_000), Some((0, 0)));
        assert_eq!(
            playback_timeline(i64::MIN, i64::MAX, 0),
            Some((u32::MAX, u32::MAX))
        );
        assert_eq!(playback_timeline(0, sec, -1), Some((0, 1_000)));
        assert_eq!(playback_timeline(0, sec, i64::MAX), Some((1_000, 1_000)));
    }
}
