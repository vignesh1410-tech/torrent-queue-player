//! The Windows media panel (System Media Transport Controls): the "now playing" box Windows shows
//! beside the volume flyout. The app puts the episode that plays there, with its position, length
//! and a picture from the episode, and takes play, pause, next, previous, stop and seek from it.
//!
//! Other programs read the same panel. A phone dock such as Orbit shows the episode and its
//! position on the phone and sends play, pause, next, previous and seek back through it, with no
//! link of its own to this app. Only the app's own entry in the panel changes; nothing else in
//! Windows is set.
//!
//! The panel is driven from one thread of its own. The window thread sends what plays
//! (`NowPlaying`) once a second; presses in the panel come back through `act`.

use std::path::PathBuf;
use std::time::Duration;

/// What the panel shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NowPlaying {
    /// "S01E27 · The episode name".
    pub title: String,
    /// The show: the torrent's or folder's name.
    pub show: String,
    pub state: State,
    /// Seconds.
    pub pos: f64,
    /// Seconds, 0 until known.
    pub dur: f64,
    /// A picture from the episode (a JPEG file), once it was taken.
    pub thumb: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// Nothing plays: the app's entry leaves the panel.
    #[default]
    Off,
    /// An episode opens or waits for data.
    Starting,
    Playing,
    Paused,
}

/// A press in the panel.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// One of the media key names the app knows ("play", "pause", "next", "prev", "stop",
    /// "seek-forward", "seek-back").
    Key(&'static str),
    /// Go to this time (seconds from the start).
    Seek(f64),
}

/// Which parts of the panel are sent again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub display: bool,
    pub status: bool,
    pub timeline: bool,
}

/// What changed between what the panel shows (`old`, sent `since` seconds ago) and what it
/// should show. Readers of the panel move the position on by themselves while it plays, so the
/// position is sent again only when it jumped (a seek), when the length became known, when the
/// state changed, and every 5 s.
pub fn change(old: &NowPlaying, new: &NowPlaying, since: f64) -> Change {
    let on = new.state != State::Off;
    let status = old.state != new.state;
    let display = on && (status && old.state == State::Off || old.title != new.title || old.show != new.show || old.thumb != new.thumb);
    let expected = if old.state == State::Playing { old.pos + since } else { old.pos };
    let jumped = (new.pos - expected).abs() > 2.5;
    let timeline = on && new.dur > 0.0 && (status || display || jumped || (old.dur - new.dur).abs() > 0.5 || since >= 5.0);
    Change { display, status, timeline }
}

/// The panel's button numbers (`SystemMediaTransportControlsButton`) as the app's key names.
pub fn button_name(button: i32) -> Option<&'static str> {
    Some(match button {
        0 => "play",
        1 => "pause",
        2 => "stop",
        4 => "seek-forward",
        5 => "seek-back",
        6 => "next",
        7 => "prev",
        _ => return None,
    })
}

/// The keyboard key that also reaches the panel as this button, if any. The app reads the media
/// keys itself (pad.rs), with the "Media keys in other programs too" choice; a press that came
/// from the keyboard is left to that, so it does not act twice and the choice still holds.
pub fn key_for(name: &str) -> Option<i32> {
    match name {
        "play" | "pause" => Some(0xB3),
        "next" => Some(0xB0),
        "prev" => Some(0xB1),
        "stop" => Some(0xB2),
        _ => None,
    }
}

/// How long after a key press a panel press counts as that same press.
pub const SAME_PRESS: Duration = Duration::from_millis(700);

/// Starts the panel for the app window `hwnd`. Returns where to send what plays; `None` when the
/// panel is not there (old Windows) or could not be opened.
#[cfg(windows)]
pub fn start(hwnd: isize, act: impl Fn(Action) + Send + Sync + 'static) -> Option<std::sync::mpsc::Sender<NowPlaying>> {
    let (tx, rx) = std::sync::mpsc::channel::<NowPlaying>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    let act = std::sync::Arc::new(act);
    std::thread::Builder::new()
        .name("media-panel".into())
        .spawn(move || {
            let panel = match win::Panel::open(hwnd, act) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("media panel: {e}");
                    let _ = ready_tx.send(false);
                    return;
                }
            };
            let _ = ready_tx.send(true);
            panel.run(rx);
        })
        .ok()?;
    ready_rx.recv_timeout(Duration::from_secs(5)).ok().filter(|ok| *ok).map(|_| tx)
}

#[cfg(not(windows))]
pub fn start(_hwnd: isize, _act: impl Fn(Action) + Send + Sync + 'static) -> Option<std::sync::mpsc::Sender<NowPlaying>> {
    None
}

#[cfg(windows)]
mod win {
    use super::{Action, NowPlaying, SAME_PRESS, State, button_name, change, key_for};
    use std::sync::Arc;
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};
    use windows::Foundation::{TimeSpan, TypedEventHandler};
    use windows::Media::{
        MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs, SystemMediaTransportControls,
        SystemMediaTransportControlsButtonPressedEventArgs, SystemMediaTransportControlsTimelineProperties,
    };
    use windows::Storage::StorageFile;
    use windows::Storage::Streams::RandomAccessStreamReference;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::{ISystemMediaTransportControlsInterop, RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::{HSTRING, factory};

    /// 100 ns ticks per second.
    const TICKS: f64 = 10_000_000.0;

    pub struct Panel {
        smtc: SystemMediaTransportControls,
    }

    impl Panel {
        pub fn open(hwnd: isize, act: Arc<dyn Fn(Action) + Send + Sync>) -> windows::core::Result<Panel> {
            // this thread is the panel's alone; the multithreaded apartment lets it wait on files
            unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            let interop = factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
            let smtc: SystemMediaTransportControls = unsafe { interop.GetForWindow(HWND(hwnd as *mut _))? };
            smtc.SetIsEnabled(false)?;
            smtc.SetIsPlayEnabled(true)?;
            smtc.SetIsPauseEnabled(true)?;
            smtc.SetIsStopEnabled(true)?;
            smtc.SetIsNextEnabled(true)?;
            smtc.SetIsPreviousEnabled(true)?;
            smtc.SetIsFastForwardEnabled(true)?;
            smtc.SetIsRewindEnabled(true)?;
            let on_button = act.clone();
            smtc.ButtonPressed(&TypedEventHandler::<SystemMediaTransportControls, SystemMediaTransportControlsButtonPressedEventArgs>::new(move |_, args| {
                if let Some(args) = args.as_ref() {
                    if let Some(name) = button_name(args.Button()?.0) {
                        press(name, &*on_button);
                    }
                }
                Ok(())
            }))?;
            let on_seek = act;
            smtc.PlaybackPositionChangeRequested(&TypedEventHandler::<SystemMediaTransportControls, PlaybackPositionChangeRequestedEventArgs>::new(move |_, args| {
                if let Some(args) = args.as_ref() {
                    let t = args.RequestedPlaybackPosition()?.Duration as f64 / TICKS;
                    on_seek(Action::Seek(t.max(0.0)));
                }
                Ok(())
            }))?;
            Ok(Panel { smtc })
        }

        /// Follows what plays until the window thread goes away.
        pub fn run(self, rx: Receiver<NowPlaying>) {
            let mut shown = NowPlaying::default();
            let mut sent_at = Instant::now();
            let mut want = NowPlaying::default();
            loop {
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(np) => want = np,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                let since = sent_at.elapsed().as_secs_f64();
                let c = change(&shown, &want, since);
                if c == Default::default() {
                    continue;
                }
                if let Err(e) = self.show(&want, c) {
                    tracing::warn!("media panel update: {e}");
                }
                if c.timeline || c.status || want.state == State::Off {
                    sent_at = Instant::now();
                }
                shown = want.clone();
            }
            let _ = self.smtc.SetIsEnabled(false);
        }

        fn show(&self, np: &NowPlaying, c: super::Change) -> windows::core::Result<()> {
            let s = &self.smtc;
            if np.state == State::Off {
                s.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
                s.DisplayUpdater()?.ClearAll()?;
                return s.SetIsEnabled(false);
            }
            if c.display {
                let d = s.DisplayUpdater()?;
                // shown as music: readers of the panel (the volume flyout, Orbit) show a title and
                // an artist, and the video fields' subtitle is not read by most of them
                d.SetType(MediaPlaybackType::Music)?;
                let m = d.MusicProperties()?;
                m.SetTitle(&HSTRING::from(np.title.as_str()))?;
                m.SetArtist(&HSTRING::from(np.show.as_str()))?;
                m.SetAlbumTitle(&HSTRING::from(np.show.as_str()))?;
                let pic = np.thumb.as_ref().and_then(|p| {
                    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(p.as_os_str())).ok()?.join().ok()?;
                    RandomAccessStreamReference::CreateFromFile(&file).ok()
                });
                match pic {
                    Some(r) => d.SetThumbnail(&r)?,
                    None => d.SetThumbnail(None)?,
                }
                d.Update()?;
                s.SetIsEnabled(true)?;
            }
            if c.status || c.display {
                s.SetPlaybackStatus(match np.state {
                    State::Playing => MediaPlaybackStatus::Playing,
                    State::Paused => MediaPlaybackStatus::Paused,
                    _ => MediaPlaybackStatus::Changing,
                })?;
            }
            if c.timeline {
                let t = SystemMediaTransportControlsTimelineProperties::new()?;
                let ticks = |secs: f64| TimeSpan { Duration: (secs.max(0.0) * TICKS) as i64 };
                t.SetStartTime(ticks(0.0))?;
                t.SetEndTime(ticks(np.dur))?;
                t.SetMinSeekTime(ticks(0.0))?;
                t.SetMaxSeekTime(ticks(np.dur))?;
                t.SetPosition(ticks(np.pos.min(np.dur)))?;
                s.UpdateTimelineProperties(&t)?;
            }
            Ok(())
        }
    }

    /// A press from the panel. One that is really a keyboard media key (the panel gets those too)
    /// is left to the app's own key reading, which already acted on it or left it alone on purpose.
    fn press(name: &'static str, act: &(dyn Fn(Action) + Send + Sync)) {
        if let Some(vk) = key_for(name) {
            // the key reader looks every 20 ms: give it time to see the same press
            std::thread::sleep(Duration::from_millis(80));
            if crate::pad::pressed_within(vk, SAME_PRESS) {
                return;
            }
        }
        act(Action::Key(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(state: State, pos: f64, dur: f64) -> NowPlaying {
        NowPlaying { title: "Episode 27".into(), show: "Show".into(), state, pos, dur, thumb: None }
    }

    #[test]
    fn first_episode_fills_the_panel() {
        let c = change(&NowPlaying::default(), &np(State::Playing, 3.0, 1400.0), 0.0);
        assert_eq!(c, Change { display: true, status: true, timeline: true });
    }

    #[test]
    fn steady_playback_sends_the_position_only_every_5_s() {
        let old = np(State::Playing, 100.0, 1400.0);
        assert_eq!(change(&old, &np(State::Playing, 102.0, 1400.0), 2.0), Change::default());
        assert!(change(&old, &np(State::Playing, 105.0, 1400.0), 5.0).timeline);
    }

    #[test]
    fn a_seek_is_sent_at_once() {
        let old = np(State::Playing, 100.0, 1400.0);
        let c = change(&old, &np(State::Playing, 400.0, 1400.0), 1.0);
        assert!(c.timeline && !c.display && !c.status);
        // paused: the position stands still, so any move is a seek
        let old = np(State::Paused, 100.0, 1400.0);
        assert!(change(&old, &np(State::Paused, 90.0, 1400.0), 1.0).timeline);
        assert!(!change(&old, &np(State::Paused, 100.0, 1400.0), 1.0).timeline);
    }

    #[test]
    fn pause_and_play_change_the_status() {
        let c = change(&np(State::Playing, 100.0, 1400.0), &np(State::Paused, 101.0, 1400.0), 1.0);
        assert!(c.status && c.timeline && !c.display);
    }

    #[test]
    fn a_new_episode_or_picture_changes_the_display() {
        let old = np(State::Playing, 1300.0, 1400.0);
        let mut new = np(State::Playing, 0.0, 1350.0);
        new.title = "Episode 28".into();
        assert!(change(&old, &new, 1.0).display);
        let mut pic = old.clone();
        pic.thumb = Some(PathBuf::from("now-playing-a.jpg"));
        assert!(change(&old, &pic, 1.0).display);
    }

    #[test]
    fn no_timeline_before_the_length_is_known() {
        let c = change(&NowPlaying::default(), &np(State::Starting, 0.0, 0.0), 0.0);
        assert!(c.display && c.status && !c.timeline);
    }

    #[test]
    fn off_sends_nothing_but_the_state() {
        let c = change(&np(State::Playing, 100.0, 1400.0), &NowPlaying::default(), 1.0);
        assert_eq!(c, Change { display: false, status: true, timeline: false });
    }

    #[test]
    fn buttons_map_to_the_app_keys() {
        assert_eq!(button_name(0), Some("play"));
        assert_eq!(button_name(1), Some("pause"));
        assert_eq!(button_name(6), Some("next"));
        assert_eq!(button_name(7), Some("prev"));
        assert_eq!(button_name(3), None); // record
        assert_eq!(key_for("play"), key_for("pause"));
        assert_eq!(key_for("next"), Some(0xB0));
        assert_eq!(key_for("seek-forward"), None);
    }
}
