//! What is playing, through the system media controls, with change events
//! instead of polling. The caller initializes a multithreaded apartment and
//! calls every method on one thread. The WinRT handlers only call the wake
//! closure, which may run on any thread.

use std::sync::Arc;

use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    MediaPropertiesChangedEventArgs, PlaybackInfoChangedEventArgs,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub title: String,
    pub artist: String,
    /// The session's raw app id, such as "Spotify.exe" or a package family name.
    pub app_id: String,
    pub playing: bool,
    pub can_toggle: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

pub struct Media {
    manager: Manager,
    changed: Arc<dyn Fn() + Send + Sync>,
    manager_token: i64,
    /// The session the last snapshot described. Actions target only this one.
    session: Option<Session>,
    properties_token: Option<i64>,
    playback_token: Option<i64>,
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
        })
    }

    /// Reads the active session. `None` when nothing is active or the session is
    /// in a state other than playing or paused, so the caller hides media.
    pub fn snapshot(&mut self) -> Option<State> {
        // A session can be replaced while its metadata is being read. Read once
        // more on the replacement so the state never mixes two sessions.
        let mut state = None;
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
            state = read(&session);
            // The manager returns the same object while it is current, so a
            // different one means the read raced a switch and is stale.
            if matches!(current(&self.manager), Ok(Some(current)) if current == session) {
                break;
            }
        }
        state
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
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        // Retry a failed subscription on the next snapshot, but never add a
        // second handler for the same event.
        if self.properties_token.is_none() {
            self.properties_token = session
                .MediaPropertiesChanged(&wake::<Session, MediaPropertiesChangedEventArgs>(
                    self.changed.clone(),
                ))
                .ok();
        }
        if self.playback_token.is_none() {
            self.playback_token = session
                .PlaybackInfoChanged(&wake::<Session, PlaybackInfoChangedEventArgs>(
                    self.changed.clone(),
                ))
                .ok();
        }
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

/// `None` unless the session is playing or paused; other states have nothing to show.
fn read(session: &Session) -> Option<State> {
    let playback = session.GetPlaybackInfo().ok()?;
    let playing = playing(playback.PlaybackStatus().ok()?)?;
    let controls = playback.Controls().ok();
    let properties = session
        .TryGetMediaPropertiesAsync()
        .ok()
        .and_then(|operation| operation.join().ok());
    let text = |value: windows::core::Result<windows::core::HSTRING>| {
        value.map(|value| value.to_string()).unwrap_or_default()
    };
    Some(State {
        title: properties
            .as_ref()
            .map(|properties| text(properties.Title()))
            .unwrap_or_default(),
        artist: properties
            .as_ref()
            .map(|properties| text(properties.Artist()))
            .unwrap_or_default(),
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
    })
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
}
