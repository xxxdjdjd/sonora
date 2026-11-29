use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::{
    MusicApi, PlaybackConfig, PlaybackEvent, PlaybackEvents, PlaybackFactory, Player, Spectrum,
    Track,
};
use tokio::sync::mpsc;

pub struct Factory {
    spotify: Arc<dyn MusicApi>,
    youtube: Arc<dyn MusicApi>,
    playback: Arc<dyn PlaybackFactory>,
    runtime: tokio::runtime::Handle,
}

impl Factory {
    pub fn new(
        spotify: Arc<dyn MusicApi>,
        youtube: Arc<dyn MusicApi>,
        playback: Arc<dyn PlaybackFactory>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            spotify,
            youtube,
            playback,
            runtime,
        }
    }
}

impl PlaybackFactory for Factory {
    fn start(&self, config: PlaybackConfig) -> (Box<dyn Player>, Box<dyn PlaybackEvents>) {
        let (player, events) = self.playback.start(config);
        let player: Arc<dyn Player> = Arc::from(player);
        let ids = Arc::new(Mutex::new(HashMap::<String, String>::new()));
        let (errors, error_events) = mpsc::unbounded_channel();

        (
            Box::new(HybridPlayer {
                inner: player,
                spotify: self.spotify.clone(),
                youtube: self.youtube.clone(),
                runtime: self.runtime.clone(),
                ids: ids.clone(),
                errors,
            }),
            Box::new(HybridEvents {
                inner: events,
                ids,
                errors: error_events,
            }),
        )
    }

    fn qualities(&self) -> Option<&'static [music::Offer]> {
        self.playback.qualities()
    }
}

struct HybridPlayer {
    inner: Arc<dyn Player>,
    spotify: Arc<dyn MusicApi>,
    youtube: Arc<dyn MusicApi>,
    runtime: tokio::runtime::Handle,
    /// Spotify track ID -> YouTube video ID and the reverse.
    ids: Arc<Mutex<HashMap<String, String>>>,
    errors: mpsc::UnboundedSender<PlaybackEvent>,
}

impl HybridPlayer {
    fn schedule(&self, spotify_id: &str, at: Duration, mode: LoadMode) -> Result<()> {
        let id = spotify_id.to_owned();
        let spotify = self.spotify.clone();
        let youtube = self.youtube.clone();
        let player = self.inner.clone();
        let ids = self.ids.clone();
        let errors = self.errors.clone();

        self.runtime.spawn(async move {
                let result = async {
                    let video_id = if let Some(found) = ids
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&id).cloned())
                    {
                        found
                    } else {
                        let track = spotify
                            .track(&id)
                            .await
                            .with_context(|| format!("cannot read Spotify track {id}"))?;
                        let query = format!("{} {}", track.name, track.artists);
                        let matches = youtube
                            .search(&query)
                            .await
                            .context("YouTube Music search failed")?;
                        let candidate = choose_match(&track, matches)
                            .context("YouTube Music did not find a playable match")?;
                        let video_id = candidate
                            .id
                            .context("YouTube Music result had no video ID")?;

                        if let Ok(mut map) = ids.lock() {
                            map.insert(id.clone(), video_id.clone());
                            map.insert(video_id.clone(), id.clone());
                        }
                        video_id
                    };

                    match mode {
                        LoadMode::Play { seamless } => player.load(&video_id, at, seamless),
                        LoadMode::Paused => player.load_paused_at(&video_id, at),
                        LoadMode::Preload { segue } => player.preload(&video_id, segue),
                    }
                }
                .await;

                if let Err(error) = result {
                    log::warn!("spotify/youtube playback: {error:#}");
                    let _ = errors.send(PlaybackEvent::Unavailable {
                        id: Some(id),
                        timed_out: false,
                    });
                }
            });

        Ok(())
    }
}

enum LoadMode {
    Play { seamless: bool },
    Paused,
    Preload { segue: bool },
}

fn choose_match(original: &Track, matches: Vec<Track>) -> Option<Track> {
    let wanted = normalise(&original.name);

    matches
        .into_iter()
        .filter(|track| track.playable && track.id.is_some())
        .max_by_key(|track| {
            let title = normalise(&track.name);
            let artist = normalise(&track.artists);
            let title_score = if title == wanted {
                100
            } else if title.contains(&wanted) || wanted.contains(&title) {
                50
            } else {
                0
            };
            let artist_score = if artist.contains(&normalise(&original.artists)) {
                30
            } else {
                0
            };
            let duration_delta = track.duration.abs_diff(original.duration).as_secs();

            title_score + artist_score - duration_delta.min(120) as i32
        })
}

fn normalise(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

impl Player for HybridPlayer {
    fn load(&self, track_id: &str, at: Duration, seamless: bool) -> Result<()> {
        self.schedule(track_id, at, LoadMode::Play { seamless })
    }

    fn load_paused_at(&self, track_id: &str, at: Duration) -> Result<()> {
        self.schedule(track_id, at, LoadMode::Paused)
    }

    fn preload(&self, track_id: &str, segue: bool) -> Result<()> {
        self.schedule(track_id, Duration::ZERO, LoadMode::Preload { segue })
    }

    fn unline(&self) {
        self.inner.unline();
    }

    fn play(&self) {
        self.inner.play();
    }

    fn pause(&self) {
        self.inner.pause();
    }

    fn seek(&self, position: Duration) {
        self.inner.seek(position);
    }

    fn set_gain(&self, gain: f32) {
        self.inner.set_gain(gain);
    }

    fn spectrum(&self) -> Option<Spectrum> {
        self.inner.spectrum()
    }
}

struct HybridEvents {
    inner: Box<dyn PlaybackEvents>,
    ids: Arc<Mutex<HashMap<String, String>>>,
    errors: mpsc::UnboundedReceiver<PlaybackEvent>,
}

#[async_trait]
impl PlaybackEvents for HybridEvents {
    async fn next(&mut self) -> Option<PlaybackEvent> {
        tokio::select! {
            event = self.inner.next() => event.map(|event| map_event(event, &self.ids)),
            event = self.errors.recv() => event,
        }
    }
}

fn spotify_id(ids: &Arc<Mutex<HashMap<String, String>>>, youtube_id: &str) -> Option<String> {
    ids.lock().ok()?.get(youtube_id).cloned()
}

fn map_event(event: PlaybackEvent, ids: &Arc<Mutex<HashMap<String, String>>>) -> PlaybackEvent {
    let map = |id: Option<String>| id.and_then(|id| spotify_id(ids, &id));

    match event {
        PlaybackEvent::Loading { id, at } => PlaybackEvent::Loading { id: map(id), at },
        PlaybackEvent::Playing { id, at } => PlaybackEvent::Playing { id: map(id), at },
        PlaybackEvent::Paused { id, at } => PlaybackEvent::Paused { id: map(id), at },
        PlaybackEvent::Position { id, at } => PlaybackEvent::Position { id: map(id), at },
        PlaybackEvent::Seeked { id, at } => PlaybackEvent::Seeked { id: map(id), at },
        PlaybackEvent::Length { id, duration } => {
            PlaybackEvent::Length { id: map(id), duration }
        }
        PlaybackEvent::Downloaded { id } => PlaybackEvent::Downloaded { id: map(id) },
        PlaybackEvent::Ended { id } => PlaybackEvent::Ended { id: map(id) },
        PlaybackEvent::SteppedBack { id } => PlaybackEvent::SteppedBack { id: map(id) },
        PlaybackEvent::Unavailable { id, timed_out } => PlaybackEvent::Unavailable {
            id: map(id),
            timed_out,
        },
        PlaybackEvent::Throttled { id } => PlaybackEvent::Throttled { id: map(id) },
        PlaybackEvent::OutputChanged { heard } => PlaybackEvent::OutputChanged {
            heard: heard.and_then(|(id, at)| spotify_id(ids, &id).map(|id| (id, at))),
        },
        PlaybackEvent::Signal { id, track } => PlaybackEvent::Signal {
            id: spotify_id(ids, &id).unwrap_or_default(),
            track,
        },
        PlaybackEvent::Refused => PlaybackEvent::Refused,
        PlaybackEvent::Gated => PlaybackEvent::Gated,
        PlaybackEvent::Blocked => PlaybackEvent::Blocked,
    }
}
