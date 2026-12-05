use super::*;
use futures_util::{StreamExt, stream};
use serde_json::json;
use spotcore_core::{MediaItem, MediaKind};
use std::collections::HashMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

struct Activity {
    user: String,
    track: String,
    context: Option<String>,
    timestamp: i64,
    playing: bool,
}

fn live_entries(body: &Value) -> Result<Vec<Activity>, Error> {
    let entities = body["entities"]
        .as_array()
        .ok_or_else(|| Error::Backend("Listening activity response has no entity list".into()))?;
    let mut latest = HashMap::<String, Activity>::new();
    for entity in entities {
        let Some(user) = entity
            .get("userEntity")
            .or_else(|| entity.get("followEntity"))
        else {
            continue;
        };
        let Some(user_uri) = user["uri"]
            .as_str()
            .filter(|uri| uri.starts_with("spotify:user:"))
        else {
            continue;
        };
        let activity = &user["activity"];
        let Some(track) = activity["entityUri"]
            .as_str()
            .filter(|uri| uri.starts_with("spotify:track:"))
        else {
            continue;
        };
        let Some(timestamp) = activity["timestamp"]
            .as_str()
            .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
            .and_then(|value| i64::try_from(value.unix_timestamp_nanos() / 1_000_000).ok())
        else {
            continue;
        };
        let context = activity["contextUri"]
            .as_str()
            .filter(|uri| !uri.is_empty())
            .map(|uri| {
                uri.strip_prefix("spotify:list:popular-release-segments-main-roles:artist_")
                    .map_or_else(|| uri.to_owned(), |id| format!("spotify:artist:{id}"))
            });
        if latest
            .get(user_uri)
            .is_none_or(|known| known.timestamp < timestamp)
        {
            latest.insert(
                user_uri.to_owned(),
                Activity {
                    user: user_uri.to_owned(),
                    track: track.to_owned(),
                    context,
                    timestamp,
                    playing: activity["isPlaying"].as_bool().unwrap_or(false),
                },
            );
        }
    }
    let mut entries: Vec<_> = latest.into_values().collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.timestamp));
    if !entities.is_empty() && entries.is_empty() {
        return Err(Error::Backend(
            "Listening activity response has no readable user activity".into(),
        ));
    }
    Ok(entries)
}

async fn metadata(api: &Api, uri: &str) -> Option<MediaItem> {
    if let Some(item) = api.cached_media(uri) {
        return Some(item);
    }
    let result = match uri.split(':').nth(1) {
        Some("track") => api.catalog().track(uri).await,
        Some("playlist") => api.playlists().playlist(uri).await,
        Some("user") => api
            .users()
            .profile_info(uri)
            .await
            .map(|profile| MediaItem {
                uri: profile.uri,
                name: profile
                    .name
                    .unwrap_or_else(|| uri.rsplit(':').next().unwrap_or(uri).to_owned()),
                kind: MediaKind::User,
                images: profile.images,
                duration_ms: None,
                uid: None,
                raw: profile.raw,
            }),
        _ => return None,
    };
    match result {
        Ok(item) => {
            api.cache_media(uri.to_owned(), Some(item.clone()));
            Some(item)
        }
        Err(error) => {
            log::debug!("Listening activity metadata unavailable: {error}");
            None
        }
    }
}

fn normalized(entry: Activity, metadata: &HashMap<String, MediaItem>) -> Value {
    let user = metadata.get(&entry.user);
    let item = metadata.get(&entry.track);
    let track = item.and_then(|item| super::details::track(item.raw.clone()).ok());
    let artist = track.as_ref().and_then(|track| track.artists.first());
    let album = track.as_ref().and_then(|track| track.album.as_ref());
    let context_uri = entry
        .context
        .as_deref()
        .or_else(|| album.map(|album| album.uri.as_str()));
    let context_name = context_uri.and_then(|uri| {
        metadata
            .get(uri)
            .map(|item| item.name.as_str())
            .or_else(|| {
                album
                    .filter(|album| album.uri == uri)
                    .map(|album| album.name.as_str())
            })
            .or_else(|| {
                track
                    .as_ref()?
                    .artists
                    .iter()
                    .find(|artist| artist.uri == uri)
                    .map(|artist| artist.name.as_str())
            })
    });
    let images = track
        .as_ref()
        .map(|track| track.album_images.as_slice())
        .filter(|images| !images.is_empty())
        .or_else(|| item.map(|item| item.images.as_slice()))
        .unwrap_or_default();
    json!({
        "user": {"uri":entry.user,"name":user.map(|user| user.name.as_str()).unwrap_or(&entry.user),"imageUrl":user.and_then(|user| user.images.first()).map(|image| image.url.as_str())},
        "timestamp":entry.timestamp, "isPlaying":entry.playing,
        "track": {"uri":entry.track,"name":item.map(|item| item.name.as_str()).unwrap_or(&entry.track),
            "imageUrl":images.first().map(|image| image.url.as_str()), "images":images,
            "artist":artist.map(|artist| json!({"uri":artist.uri,"name":artist.name})),
            "artists":track.as_ref().map(|track| &track.artists), "album":album,
            "context":{"uri":context_uri,"name":context_name}}
    })
}

fn legacy_fallback(body: Value, live_error: Error) -> Result<Value, Error> {
    match body["friends"].as_array() {
        Some(friends)
            if friends.iter().any(|friend| {
                friend
                    .pointer("/user/uri")
                    .and_then(Value::as_str)
                    .is_some()
                    && friend
                        .pointer("/track/uri")
                        .and_then(Value::as_str)
                        .is_some()
                    && friend
                        .pointer("/timestamp")
                        .and_then(Value::as_i64)
                        .is_some()
            }) =>
        {
            Ok(body)
        }
        _ => Err(live_error),
    }
}

pub(super) async fn read(api: &Api) -> Result<Value, Error> {
    let live = async {
        let body = api
            .request(
                "POST",
                "https://spclient.wg.spotify.com/listening-activity/v1/feed",
                Some(json!({"unused":true,"resultLimit":50})),
            )
            .await?;
        live_entries(&body)
    }
    .await;
    let entries = match live {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!("Live listening activity unavailable; trying the buddy list: {error}");
            let fallback = api
                .request(
                    "GET",
                    "https://guc-spclient.spotify.com/presence-view/v1/buddylist",
                    None,
                )
                .await?;
            return legacy_fallback(fallback, error);
        }
    };
    let mut uris = std::collections::BTreeSet::new();
    for entry in &entries {
        uris.insert(entry.user.clone());
        uris.insert(entry.track.clone());
        if let Some(uri) = entry
            .context
            .as_ref()
            .filter(|uri| uri.starts_with("spotify:playlist:"))
        {
            uris.insert(uri.clone());
        }
    }
    let metadata: HashMap<_, _> = stream::iter(
        uris.into_iter()
            .map(|uri| async move { metadata(api, &uri).await.map(|item| (uri, item)) }),
    )
    .buffer_unordered(4)
    .filter_map(|item| async { item })
    .collect()
    .await;
    Ok(
        json!({"friends":entries.into_iter().map(|entry| normalized(entry, &metadata)).collect::<Vec<_>>()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(user: &str, track: &str, timestamp: &str, playing: bool) -> Value {
        json!({"userEntity":{"uri":user,"activity":{"entityUri":track,"timestamp":timestamp,"isPlaying":playing}}})
    }
    #[test]
    fn live_activity_keeps_latest_entry_and_playing_status() {
        let body = json!({"entities":[
            row("spotify:user:a","spotify:track:old","2026-12-05T01:00:00Z",false),
            row("spotify:user:b","spotify:track:b","2026-12-05T02:00:00Z",false),
            row("spotify:user:a","spotify:track:new","2026-12-05T03:00:00Z",true)
        ]});
        let entries = live_entries(&body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].track, "spotify:track:new");
        let result = normalized(entries.into_iter().next().unwrap(), &HashMap::new());
        assert_eq!(result["isPlaying"], true);
        assert_eq!(result["track"]["uri"], "spotify:track:new");
        assert!(result["timestamp"].as_i64().unwrap() > 0);
    }
    #[test]
    fn missing_or_unreadable_live_activity_is_not_an_empty_feed() {
        assert!(live_entries(&json!({})).is_err());
        assert!(
            live_entries(
                &json!({"entities":[{"userEntity":{"uri":"spotify:user:a","activity":{}}}]})
            )
            .is_err()
        );
        assert!(live_entries(&json!({"entities":[]})).unwrap().is_empty());
    }
    #[test]
    fn fallback_cannot_hide_a_failed_live_read_as_no_friends() {
        assert!(legacy_fallback(json!({"friends":[]}), Error::Timeout).is_err());
        assert!(legacy_fallback(json!({}), Error::Timeout).is_err());
        assert!(legacy_fallback(json!({"friends":[{"user":{}}]}), Error::Timeout).is_err());
        assert!(legacy_fallback(json!({"friends":[{"user":{"uri":"spotify:user:a"},"track":{"uri":"spotify:track:t"},"timestamp":1000}]}), Error::Timeout).is_ok());
    }

    #[test]
    fn normalization_preserves_profile_track_and_context_metadata() {
        let mut row = row(
            "spotify:user:a",
            "spotify:track:t",
            "2026-12-05T03:00:00Z",
            true,
        );
        row["userEntity"]["activity"]["contextUri"] = json!("spotify:playlist:p");
        let entry = live_entries(&json!({"entities":[row]}))
            .unwrap()
            .pop()
            .unwrap();
        let track = json!({"uri":"spotify:track:t","name":"Song","artists":{"items":[{"uri":"spotify:artist:b","profile":{"name":"Band"}}]},"albumOfTrack":{"uri":"spotify:album:c","name":"Album","coverArt":{"sources":[{"url":"https://example.test/cover.jpg"}]}}});
        let item = |uri: &str, name: &str, kind, raw| MediaItem {
            uri: uri.into(),
            name: name.into(),
            kind,
            images: Vec::new(),
            duration_ms: None,
            uid: None,
            raw,
        };
        let data = HashMap::from([
            (
                "spotify:user:a".into(),
                item("spotify:user:a", "Friend", MediaKind::User, Value::Null),
            ),
            (
                "spotify:track:t".into(),
                item("spotify:track:t", "Song", MediaKind::Track, track),
            ),
            (
                "spotify:playlist:p".into(),
                item(
                    "spotify:playlist:p",
                    "Playlist",
                    MediaKind::Playlist,
                    Value::Null,
                ),
            ),
        ]);
        let result = normalized(entry, &data);
        assert_eq!(result["user"]["name"], "Friend");
        assert_eq!(result["track"]["name"], "Song");
        assert_eq!(result["track"]["artist"]["name"], "Band");
        assert_eq!(result["track"]["album"]["name"], "Album");
        assert_eq!(result["track"]["context"]["name"], "Playlist");
    }
}
