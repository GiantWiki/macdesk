use crate::browser_media::merge_media_with_browser_fallback;
use macdesk_core::state::{MediaKind, MediaState};
use macdesk_core::lyrics::Lyrics;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Media::MediaPlaybackType;
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession,
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
    PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::SetEvent;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE,
    VK_MEDIA_PREV_TRACK,
};

/// Persistent WinRT SMTC watcher: obtains `SessionManager` ONCE and binds OS event callbacks
/// (`CurrentSessionChanged` / `PlaybackInfoChanged` / `MediaPropertiesChanged`) to signal `wake_event`
/// — ZERO periodic `RequestAsync().join()` polling, with full `EventRegistrationToken` revocation on Drop!
pub struct MediaWatcher {
    mgr: GlobalSystemMediaTransportControlsSessionManager,
    mgr_token: Option<i64>,
    sessions_token: Option<i64>,
    wake_raw: isize,
    alive: Arc<AtomicBool>,
    sessions: Vec<WatchedSession>,
}

struct WatchedSession {
    session: GlobalSystemMediaTransportControlsSession,
    playback: Option<i64>,
    properties: Option<i64>,
    timeline: Option<i64>,
    metadata_dirty: Arc<AtomicBool>,
    metadata: Option<MediaMetadata>,
    metadata_retry_at: Option<Instant>,
}

#[derive(Default)]
struct MediaMetadata {
    title: String,
    artist: String,
    app_name: String,
    kind: MediaKind,
}

impl Drop for WatchedSession {
    fn drop(&mut self) {
        if let Some(token) = self.playback {
            let _ = self.session.RemovePlaybackInfoChanged(token);
        }
        if let Some(token) = self.properties {
            let _ = self.session.RemoveMediaPropertiesChanged(token);
        }
        if let Some(token) = self.timeline {
            let _ = self.session.RemoveTimelinePropertiesChanged(token);
        }
    }
}

unsafe impl Send for MediaWatcher {}

impl MediaWatcher {
    pub fn new(wake_event: HANDLE) -> Option<Self> {
        let mgr = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .ok()?
            .join()
            .ok()?;
        let wake_raw = wake_event.0 as isize;
        let alive = Arc::new(AtomicBool::new(true));
        let alive_cb = alive.clone();
        let mgr_token = mgr
            .CurrentSessionChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSessionManager,
                CurrentSessionChangedEventArgs,
            >::new(move |_, _| {
                if alive_cb.load(Ordering::Acquire) {
                    unsafe {
                        let _ = SetEvent(HANDLE(wake_raw as *mut _));
                    }
                }
                Ok(())
            }))
            .ok();
        let alive_cb = alive.clone();
        let sessions_token = mgr.SessionsChanged(&TypedEventHandler::<
            GlobalSystemMediaTransportControlsSessionManager, SessionsChangedEventArgs,
        >::new(move |_, _| {
            if alive_cb.load(Ordering::Acquire) {
                unsafe { let _ = SetEvent(HANDLE(wake_raw as *mut _)); }
            }
            Ok(())
        })).ok();
        Some(Self {
            mgr,
            mgr_token,
            sessions_token,
            wake_raw,
            alive,
            sessions: Vec::new(),
        })
    }

    pub fn read_state(&mut self) -> MediaState {
        let sessions = available_sessions(&self.mgr);
        self.sessions.retain(|watched| sessions.contains(&watched.session));
        for session in &sessions {
            if self.sessions.iter().any(|seen| &seen.session == session) {
                continue;
            }
            let w1 = self.wake_raw;
            let a1 = self.alive.clone();
            let t_play = session
                .PlaybackInfoChanged(&TypedEventHandler::<
                    GlobalSystemMediaTransportControlsSession,
                    PlaybackInfoChangedEventArgs,
                >::new(move |_, _| {
                    if a1.load(Ordering::Acquire) {
                        unsafe {
                            let _ = SetEvent(HANDLE(w1 as *mut _));
                        }
                    }
                    Ok(())
                }))
                .ok();
            let w2 = self.wake_raw;
            let a2 = self.alive.clone();
            let metadata_dirty = Arc::new(AtomicBool::new(true));
            let on_metadata_changed = metadata_dirty.clone();
            let t_prop = session
                .MediaPropertiesChanged(&TypedEventHandler::<
                    GlobalSystemMediaTransportControlsSession,
                    MediaPropertiesChangedEventArgs,
                >::new(move |_, _| {
                    if a2.load(Ordering::Acquire) {
                        on_metadata_changed.store(true, Ordering::Release);
                        unsafe {
                            let _ = SetEvent(HANDLE(w2 as *mut _));
                        }
                    }
                    Ok(())
                }))
                .ok();
            let wake = self.wake_raw;
            let alive = self.alive.clone();
            let timeline = session.TimelinePropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession, TimelinePropertiesChangedEventArgs,
            >::new(move |_, _| {
                if alive.load(Ordering::Acquire) {
                    unsafe { let _ = SetEvent(HANDLE(wake as *mut _)); }
                }
                Ok(())
            })).ok();
            self.sessions.push(WatchedSession {
                session: session.clone(), playback: t_play, properties: t_prop, timeline,
                metadata_dirty, metadata: None, metadata_retry_at: None,
            });
        }
        let Some(watched) = sessions.first().and_then(|selected|
            self.sessions.iter_mut().find(|watched| &watched.session == selected)) else {
            return merge_media_with_browser_fallback(MediaState::default());
        };

        // Playback and seek events carry no new title or artist. Keep the last metadata
        // so those events do not wait on another asynchronous query to the player.
        let now = Instant::now();
        let metadata_changed = watched.metadata_dirty.swap(false, Ordering::AcqRel);
        let retry_due = watched.metadata_retry_at.is_some_and(|deadline| now >= deadline);
        if metadata_changed || retry_due
            || (watched.properties.is_none() && watched.metadata_retry_at.is_none())
        {
            if let Some(metadata) = read_media_metadata(&watched.session) {
                watched.metadata = Some(metadata);
                watched.metadata_retry_at = None;
            } else {
                watched.metadata_retry_at = Some(now + Duration::from_secs(1));
            }
        }
        let empty = MediaMetadata::default();
        let smtc = read_session_state(&watched.session, watched.metadata.as_ref().unwrap_or(&empty));
        merge_media_with_browser_fallback(smtc)
    }
}

impl Drop for MediaWatcher {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.sessions.clear();
        if let Some(t) = self.mgr_token.take() {
            let _ = self.mgr.RemoveCurrentSessionChanged(t);
        }
        if let Some(t) = self.sessions_token.take() {
            let _ = self.mgr.RemoveSessionsChanged(t);
        }
    }
}

fn is_playing(session: &GlobalSystemMediaTransportControlsSession) -> bool {
    session
        .GetPlaybackInfo()
        .and_then(|p| p.PlaybackStatus())
        .map(|s| s == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
        .unwrap_or(false)
}

fn available_sessions(mgr: &GlobalSystemMediaTransportControlsSessionManager) -> Vec<GlobalSystemMediaTransportControlsSession> {
    let mut sessions: Vec<_> = mgr.GetSessions().map(|all| all.into_iter().collect()).unwrap_or_default();
    let current = mgr.GetCurrentSession().ok();
    if let Some(session) = &current {
        if !sessions.contains(session) {
            sessions.push(session.clone());
        }
    }
    sessions.sort_by_cached_key(|session| (!is_playing(session), current.as_ref() != Some(session)));
    sessions
}

fn read_media_metadata(session: &GlobalSystemMediaTransportControlsSession) -> Option<MediaMetadata> {
    let app_name = session.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_default();
    let props = session.TryGetMediaPropertiesAsync().ok()?.join().ok()?;
    Some(MediaMetadata {
        title: props.Title().map(|s| s.to_string()).unwrap_or_default(),
        artist: props.Artist().map(|s| s.to_string()).unwrap_or_default(),
        app_name,
        kind: match props.PlaybackType().and_then(|kind| kind.Value()).ok() {
            Some(MediaPlaybackType::Music) => MediaKind::Music,
            Some(MediaPlaybackType::Video) => MediaKind::Video,
            Some(MediaPlaybackType::Image) => MediaKind::Image,
            _ => MediaKind::Unknown,
        },
    })
}

fn read_session_state(session: &GlobalSystemMediaTransportControlsSession, metadata: &MediaMetadata) -> MediaState {
    let playing = is_playing(session);
    let (pos_sec, dur_sec) = session
        .GetTimelineProperties()
        .ok()
        .map(|tl| {
            let pos = tl.Position().map(|d| d.Duration as f64 / 10_000_000.0).unwrap_or(0.0);
            let end = tl.EndTime().map(|d| d.Duration as f64 / 10_000_000.0).unwrap_or(0.0);
            let elapsed = if playing && end > 0.0 {
                tl.LastUpdatedTime().ok().map(|updated| {
                    const UNIX_EPOCH_IN_WINDOWS_TICKS: i64 = 116_444_736_000_000_000;
                    let now = UNIX_EPOCH_IN_WINDOWS_TICKS + chrono::Utc::now().timestamp_millis() * 10_000;
                    let age = (now.saturating_sub(updated.UniversalTime)) as f64 / 10_000_000.0;
                    if (0.0..=end).contains(&age) { age } else { 0.0 }
                }).unwrap_or(0.0)
            } else {
                0.0
            };
            let position = if end > 0.0 { (pos + elapsed).clamp(0.0, end) } else { pos.max(0.0) };
            (position, end.max(0.0))
        })
        .unwrap_or((0.0, 0.0));

    MediaState {
        seekable: seek_bounds(session, dur_sec).is_some(),
        active: !metadata.title.is_empty() || playing,
        playing,
        kind: metadata.kind,
        title: metadata.title.clone(),
        artist: metadata.artist.clone(),
        app_name: metadata.app_name.clone(),
        pos_sec,
        dur_sec,
    }
}

fn seek_bounds(session: &GlobalSystemMediaTransportControlsSession, duration: f64) -> Option<(i64, i64)> {
    if !duration.is_finite() || duration <= 1.0
        || !session.GetPlaybackInfo().ok()?.Controls().ok()?.IsPlaybackPositionEnabled().ok()? {
        return None;
    }
    let timeline = session.GetTimelineProperties().ok()?;
    let lo = timeline.MinSeekTime().ok()?.Duration;
    let hi = timeline.MaxSeekTime().ok()?.Duration;
    // Refuse live/sliding timelines rather than treating their current edge as a fixed end.
    (lo == 0 && hi > 0 && timeline.EndTime().ok()?.Duration == hi).then_some((lo, hi))
}

pub fn seek_track(track: &(String, String, String), position: f64) -> Option<bool> {
    if !position.is_finite() { return None; }
    let mgr = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().ok()?.join().ok()?;
    let sessions = available_sessions(&mgr);
    let session = sessions.first()?;
    let meta = read_media_metadata(session)?;
    if (&meta.app_name, &meta.title, &meta.artist) != (&track.0, &track.1, &track.2)
        || meta.title.is_empty() { return None; }
    let duration = session.GetTimelineProperties().ok()?.EndTime().ok()?.Duration as f64 / 10_000_000.0;
    let (lo, hi) = seek_bounds(session, duration)?;
    let target = (position * 10_000_000.0).round() as i64;
    session.TryChangePlaybackPositionAsync(target.clamp(lo, hi)).ok()?.join().ok()
}

fn app_ids_match(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let normalize = |value: &str| {
        value
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(value)
            .trim()
            .trim_end_matches(".exe")
            .to_ascii_lowercase()
    };
    let left = normalize(left);
    let right = normalize(right);
    !left.is_empty() && left == right
}

/// Run only on a cover worker. Never wait for a player on the event hub or UI thread.
pub fn track_cover(track: &(String, String, String)) -> Option<Vec<u8>> {
    let mgr = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().ok()?.join().ok()?;
    for session in available_sessions(&mgr) {
        let app_name = session.SourceAppUserModelId().ok().map(|id| id.to_string()).unwrap_or_default();
        let props = match session.TryGetMediaPropertiesAsync().ok().and_then(|op| op.join().ok()) {
            Some(props) => props,
            None => continue,
        };
        let title = props.Title().ok().map(|s| s.to_string()).unwrap_or_default();
        let artist = props.Artist().map(|a| a.to_string()).unwrap_or_default();
        if title != track.1 || artist != track.2 {
            continue;
        }
        if !track.0.is_empty() && !app_name.is_empty() && !app_ids_match(&app_name, &track.0) {
            continue;
        }
        if let Ok(thumbnail) = props.Thumbnail() {
            if let Ok(stream) = thumbnail.OpenReadAsync().and_then(|op| op.join()) {
                if let Some(pixels) = decode_cover(stream) {
                    return Some(pixels);
                }
            }
        }
    }
    None
}

fn decode_cover(stream: windows::Storage::Streams::IRandomAccessStreamWithContentType) -> Option<Vec<u8>> {
    use windows::Graphics::Imaging::*;
    if stream.Size().ok()? > 8 * 1024 * 1024 { return None; }
    let decoder = BitmapDecoder::CreateAsync(&stream).ok()?.join().ok()?;
    if decoder.PixelWidth().ok()?.checked_mul(decoder.PixelHeight().ok()?)? > 16_777_216 {
        return None;
    }
    let transform = BitmapTransform::new().ok()?;
    transform.SetScaledWidth(96).ok()?;
    transform.SetScaledHeight(96).ok()?;
    let pixels = decoder.GetPixelDataTransformedAsync(
        BitmapPixelFormat::Bgra8, BitmapAlphaMode::Premultiplied, &transform,
        ExifOrientationMode::IgnoreExifOrientation, ColorManagementMode::DoNotColorManage,
    ).ok()?.join().ok()?.DetachPixelData().ok()?;
    (pixels.len() == 96 * 96 * 4).then(|| pixels.to_vec())
}

pub fn query_media_state() -> MediaState {
    let Ok(op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync() else {
        return MediaState::default();
    };
    let Ok(mgr) = op.join() else {
        return MediaState::default();
    };
    let smtc = available_sessions(&mgr)
        .first()
        .map(|session| {
            let metadata = read_media_metadata(session).unwrap_or_default();
            read_session_state(session, &metadata)
        })
        .unwrap_or_default();
    merge_media_with_browser_fallback(smtc)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsMatch {
    track_name: String,
    artist_name: String,
    duration: f64,
    synced_lyrics: Option<String>,
}

#[derive(Deserialize)]
struct NetEaseSearch {
    result: Option<NetEaseSearchResults>,
}

#[derive(Deserialize)]
struct NetEaseSearchResults {
    #[serde(default)]
    songs: Vec<NetEaseSong>,
}

#[derive(Deserialize)]
struct NetEaseSong {
    id: u64,
    name: String,
    duration: f64,
    artists: Vec<NetEaseArtist>,
}

#[derive(Deserialize)]
struct NetEaseArtist {
    name: String,
}

#[derive(Deserialize)]
struct NetEaseLyrics {
    lrc: Option<NetEaseLyricText>,
}

#[derive(Deserialize)]
struct NetEaseLyricText {
    lyric: String,
}

struct Recording<T> {
    title: String,
    artists: Vec<String>,
    duration: f64,
    value: T,
}

fn percent_encode(value: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn normalize_label(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn normalize_artists<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut artists: Vec<_> = names.into_iter()
        .flat_map(|name| name.split(" / "))
        .flat_map(|name| name.split(['、', '；']))
        .map(normalize_label)
        .filter(|name| !name.is_empty())
        .collect();
    artists.sort_unstable();
    artists.dedup();
    artists
}

fn ranked_recordings<T>(track: &MediaState, mut recordings: Vec<Recording<T>>) -> Vec<T> {
    let title = normalize_label(&track.title);
    let artists = normalize_artists([track.artist.as_str()]);
    let known_duration = track.has_lyrics_duration();
    recordings.retain(|recording| {
        recording.duration.is_finite() && recording.duration > 0.0
            && normalize_label(&recording.title) == title
            && (!known_duration || (track.dur_sec - recording.duration).abs() <= 3.0)
            && (artists.is_empty() || {
                let credited = normalize_artists(recording.artists.iter().map(String::as_str));
                if artists.len() == 1 {
                    credited.contains(&artists[0])
                } else {
                    credited == artists
                }
            })
    });
    let Some(first) = recordings.first() else {
        return Vec::new();
    };

    // Incomplete browser metadata is useful only if it points to one artist or version.
    if artists.is_empty() {
        let names = normalize_artists(first.artists.iter().map(String::as_str));
        if names.is_empty() || recordings.iter().any(|recording|
            normalize_artists(recording.artists.iter().map(String::as_str)) != names)
        {
            return Vec::new();
        }
    }
    if known_duration {
        recordings.sort_by(|left, right| {
            (track.dur_sec - left.duration).abs().total_cmp(&(track.dur_sec - right.duration).abs())
        });
    } else {
        let shortest = recordings.iter().map(|item| item.duration).fold(f64::INFINITY, f64::min);
        if recordings.iter().any(|item| item.duration - shortest > 3.0) {
            return Vec::new();
        }
    }
    recordings.into_iter().map(|recording| recording.value).collect()
}

fn lookup_lrclib(track: &MediaState) -> anyhow::Result<Option<Lyrics>> {
    let mut url = format!("https://lrclib.net/api/search?track_name={}", percent_encode(track.title.trim()));
    if !track.artist.trim().is_empty() {
        url.push_str("&artist_name=");
        url.push_str(&percent_encode(track.artist.trim()));
    }
    let response = crate::winhttp::http_get_text_timeout(&url, None, 3500)?;
    let results: Vec<LyricsMatch> = serde_json::from_str(&response)?;
    let recordings = results.into_iter().map(|item| Recording {
        title: item.track_name,
        artists: vec![item.artist_name],
        duration: item.duration,
        value: item.synced_lyrics,
    }).collect();
    Ok(ranked_recordings(track, recordings).into_iter().flatten()
        .find_map(|timed| Lyrics::parse(&timed)))
}

fn lookup_netease(track: &MediaState) -> anyhow::Result<Option<Lyrics>> {
    let keywords = format!("{} {}", track.title.trim(), track.artist.trim());
    let query = percent_encode(keywords.trim());
    let url = format!("https://music.163.com/api/search/get?type=1&limit=12&s={query}");
    let response = crate::winhttp::http_get_text_timeout(&url, None, 3500)?;
    let results: NetEaseSearch = serde_json::from_str(&response)?;
    let recordings = results.result.into_iter().flat_map(|result| result.songs).map(|song| Recording {
        title: song.name,
        artists: song.artists.into_iter().map(|artist| artist.name).collect(),
        duration: song.duration / 1000.0,
        value: song.id,
    }).collect();
    for id in ranked_recordings(track, recordings).into_iter().take(2) {
        let url = format!("https://music.163.com/api/song/lyric?id={id}&lv=-1&kv=-1&tv=-1");
        let response = crate::winhttp::http_get_text_timeout(&url, None, 3500)?;
        let result: NetEaseLyrics = serde_json::from_str(&response)?;
        if let Some(lyrics) = result.lrc.and_then(|lrc| Lyrics::parse(&lrc.lyric)) {
            return Ok(Some(lyrics));
        }
    }
    Ok(None)
}

/// Look up synced lyrics by public track metadata. The caller runs this off the UI thread.
pub fn lookup_synced_lyrics(track: &MediaState) -> anyhow::Result<Option<Lyrics>> {
    if !track.can_lookup_lyrics() {
        return Ok(None);
    }
    match lookup_lrclib(track) {
        Ok(Some(lyrics)) => Ok(Some(lyrics)),
        Ok(None) | Err(_) => lookup_netease(track),
    }
}

#[cfg(test)]
mod lyrics_tests {
    use super::*;

    #[test]
    fn decodes_local_artwork_to_a_bounded_bgra_tile() -> anyhow::Result<()> {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        use windows::Storage::StorageFile;
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap().parent().unwrap().join("assets").join("macdesk.png");
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()?; }
        let decoded = (|| -> windows::core::Result<_> {
            let png = StorageFile::GetFileFromPathAsync(&windows::core::HSTRING::from(file.as_os_str()))?.join()?;
            Ok(decode_cover(png.OpenReadAsync()?.join()?))
        })();
        unsafe { CoUninitialize(); }
        let pixels = decoded?.expect("expected decoded cover pixels");
        assert_eq!(pixels.len(), 96 * 96 * 4);
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 0));
        Ok(())
    }

    #[test]
    fn matches_synced_lyrics_by_song_artist_and_duration() {
        let json = r#"[
            {"trackName":"歌曲","artistName":"其他歌手","duration":180,"syncedLyrics":"[00:01]wrong artist"},
            {"trackName":"歌曲","artistName":"歌手","duration":205,"syncedLyrics":"[00:01]wrong version"},
            {"trackName":"歌曲","artistName":"歌手","duration":180,"syncedLyrics":null},
            {"trackName":"歌曲","artistName":"歌手","duration":182,"syncedLyrics":"[00:01]valid alternate"},
            {"trackName":"歌曲","artistName":"歌手","duration":180.4,"syncedLyrics":"[00:01]nearest"}
        ]"#;
        let records = || serde_json::from_str::<Vec<LyricsMatch>>(json).unwrap().into_iter().map(|item| Recording {
            title: item.track_name,
            artists: vec![item.artist_name],
            duration: item.duration,
            value: item.synced_lyrics,
        }).collect();
        let mut track = MediaState {
            title: "歌曲".into(),
            artist: "歌手".into(),
            dur_sec: 180.0,
            ..MediaState::default()
        };
        let ranked = ranked_recordings(&track, records());
        assert_eq!(ranked.into_iter().flatten().next().as_deref(), Some("[00:01]nearest"));
        track.dur_sec = 190.0;
        assert!(ranked_recordings(&track, records()).is_empty());
        track.dur_sec = 0.0;
        assert!(ranked_recordings(&track, records()).is_empty());
        track.dur_sec = 180.0;
        track.artist.clear();
        assert!(ranked_recordings(&track, records()).is_empty());
        assert_eq!(percent_encode("歌 & +"), "%E6%AD%8C%20%26%20%2B");
    }

    #[test]
    fn matches_netease_web_title_with_parenthetical_alias() {
        let track = MediaState {
            active: true,
            kind: MediaKind::Music,
            app_name: "msedge.exe".into(),
            title: "原点 (Stasis)".into(),
            artist: "TREEZY".into(),
            dur_sec: 160.0,
            ..MediaState::default()
        };
        assert!(track.can_lookup_lyrics());
        let recordings = vec![
            Recording {
                title: "原点".into(),
                artists: vec!["孙燕姿".into()],
                duration: 248.0,
                value: 1u64,
            },
            Recording {
                title: "原点 (Stasis)".into(),
                artists: vec!["TREEZY".into()],
                duration: 160.0,
                value: 3463419865u64,
            },
        ];
        assert_eq!(ranked_recordings(&track, recordings), vec![3463419865]);
        assert!(Lyrics::parse("").is_none());
    }

    #[test]
    #[ignore = "depends on live LRCLIB availability"]
    fn fetches_synced_lyrics_for_a_known_recording() {
        let track = MediaState {
            active: true,
            title: "Imagine".into(),
            artist: "John Lennon".into(),
            dur_sec: 188.0,
            ..MediaState::default()
        };
        let lyrics = lookup_synced_lyrics(&track).unwrap().expect("known recording");
        assert!(lyrics.line_at(30.0).is_some());
    }

    #[test]
    #[ignore = "depends on live NetEase Music availability"]
    fn fetches_synced_lyrics_for_edge_recording_missing_in_lrclib() {
        let track = MediaState {
            active: true,
            kind: MediaKind::Music,
            app_name: "msedge.exe".into(),
            title: "时钟嘀嗒".into(),
            artist: "哆啦慢".into(),
            dur_sec: 204.0,
            ..MediaState::default()
        };
        let lyrics = lookup_synced_lyrics(&track).unwrap().expect("known browser recording");
        assert!(lyrics.line_at(50.0).is_some());
    }

    #[test]
    #[ignore = "depends on live NetEase Music availability"]
    fn fetches_synced_lyrics_for_netease_web_stasis_track() {
        let track = MediaState {
            active: true,
            kind: MediaKind::Music,
            app_name: "msedge.exe".into(),
            title: "原点 (Stasis)".into(),
            artist: "TREEZY".into(),
            dur_sec: 160.0,
            ..MediaState::default()
        };
        let lyrics = lookup_synced_lyrics(&track).unwrap().expect("netease web recording");
        assert!(lyrics.line_at(30.0).is_some());
    }

    #[test]
    #[ignore = "depends on live NetEase Music availability"]
    fn fetches_synced_lyrics_for_a_browser_track_with_multiple_artists() {
        let track = MediaState {
            active: true,
            kind: MediaKind::Music,
            app_name: "msedge.exe".into(),
            title: "营火Feat.万妮达Vinida Weng".into(),
            artist: "JinJiBeWater_隼 / 万妮达Vinida Weng".into(),
            dur_sec: 189.779458,
            ..MediaState::default()
        };
        let lyrics = lookup_synced_lyrics(&track).unwrap().expect("known duet");
        assert!(lyrics.line_at(50.0).is_some());
    }
}

pub fn media_control(action: &str) {
    if let Ok(op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync() {
        if let Ok(mgr) = op.join() {
            if let Some(session) = available_sessions(&mgr).first() {
                let ok = match action {
                    "toggle" | "playpause" => session.TryTogglePlayPauseAsync().ok().and_then(|o| o.join().ok()).unwrap_or(false),
                    "next" => session.TrySkipNextAsync().ok().and_then(|o| o.join().ok()).unwrap_or(false),
                    "prev" => session.TrySkipPreviousAsync().ok().and_then(|o| o.join().ok()).unwrap_or(false),
                    _ => false,
                };
                if ok {
                    return;
                }
            }
        }
    }
    // Fallback to OS media key events
    let vk = match action {
        "toggle" | "playpause" => VK_MEDIA_PLAY_PAUSE.0 as u8,
        "next" => VK_MEDIA_NEXT_TRACK.0 as u8,
        "prev" => VK_MEDIA_PREV_TRACK.0 as u8,
        _ => return,
    };
    unsafe {
        keybd_event(vk, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(vk, 0, KEYEVENTF_KEYUP, 0);
    }
}
