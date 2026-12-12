//! A catalogue song's artists, an artist's similar artists and an artist's top songs: what the
//! player's Autoplay builds on (more music like the song that ends the queue).
//!
//! Every method blocks on the network: call them off the UI thread. A 404 is an empty answer.

use crate::api::check_id;
use crate::client::Client;
use crate::models::{Artist, Song};
use crate::wire::{self, Res};
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Most items asked of an artist view at once.
const VIEW_MAX: u32 = 30;

impl Client {
    /// The artists of a catalogue song, its main artist first (the song's `artists`
    /// relationship).
    pub fn song_artists(&self, song_id: &str) -> Result<Vec<Artist>> {
        let path = format!("/v1/catalog/{}/songs/{}/artists", self.storefront, check_id(song_id)?);
        match self.api_text(&path, &[])? {
            Some(body) => artists_body(&body).with_context(|| format!("GET {path}")),
            None => Ok(Vec::new()),
        }
    }

    /// Artists Apple Music finds similar to a catalogue artist (its `similar-artists` view), at
    /// most `limit` (1 to 30), most similar first.
    pub fn similar_artists(&self, artist_id: &str, limit: u32) -> Result<Vec<Artist>> {
        self.artist_view(artist_id, "similar-artists", limit, wire::artist)
    }

    /// A catalogue artist's most popular songs (its `top-songs` view), at most `limit` (1 to 30).
    /// Songs not playable in this storefront come with no catalogue id.
    pub fn artist_top_songs(&self, artist_id: &str, limit: u32) -> Result<Vec<Song>> {
        self.artist_view(artist_id, "top-songs", limit, wire::song)
    }

    fn artist_view<A: DeserializeOwned, T>(&self, artist_id: &str, view: &str, limit: u32, map: fn(Res<A>) -> Option<T>) -> Result<Vec<T>> {
        let path = format!("/v1/catalog/{}/artists/{}/view/{view}", self.storefront, check_id(artist_id)?);
        let limit = limit.clamp(1, VIEW_MAX).to_string();
        match self.api_text(&path, &[("limit", limit.as_str())])? {
            Some(body) => view_body(&body, view, map).with_context(|| format!("GET {path}")),
            None => Ok(Vec::new()),
        }
    }
}

/// The artists in an answer about a song's artists: the relationship itself
/// (`songs/{id}/artists`, a list of artists), or a song with its artists relationship
/// (`songs/{id}?include=artists`). Anything else in the list is skipped.
pub(crate) fn artists_body(body: &str) -> Result<Vec<Artist>> {
    let mut v: Value = serde_json::from_str(body).context("artists: response is not JSON")?;
    let data = match v.get_mut("data").map(Value::take) {
        Some(Value::Array(mut items)) if items.first().and_then(|i| i.get("type")).and_then(Value::as_str) == Some("songs") => {
            items[0].pointer_mut("/relationships/artists/data").map(Value::take)
        }
        other => other,
    };
    Ok(wire::items_from_value(data).into_iter().filter_map(wire::artist).collect())
}

/// The items of an artist view: the view endpoint answers with them in `data`; an artist fetched
/// with `views=` carries them in `data[0].views.<view>.data`. Items `map` does not take (music
/// videos among top songs, say) are skipped.
pub(crate) fn view_body<A: DeserializeOwned, T>(body: &str, view: &str, map: fn(Res<A>) -> Option<T>) -> Result<Vec<T>> {
    let mut v: Value = serde_json::from_str(body).with_context(|| format!("{view}: response is not JSON"))?;
    let data = match v.get_mut("data").map(Value::take) {
        Some(Value::Array(mut items)) if items.first().is_some_and(|i| i.get("views").is_some()) => {
            items[0].get_mut("views").and_then(|vs| vs.get_mut(view)).and_then(|x| x.get_mut("data")).map(Value::take)
        }
        other => other,
    };
    Ok(wire::items_from_value(data).into_iter().filter_map(map).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `GET /v1/catalog/us/songs/1440000001/artists`: a featured artist after the main one.
    const SONG_ARTISTS: &str = r#"{"data":[
        {"id":"100001","type":"artists","href":"/v1/catalog/us/artists/100001",
         "attributes":{"name":"Main Artist","genreNames":["Pop"],"url":"https://music.apple.com/us/artist/x/100001",
           "artwork":{"url":"https://is1-ssl.mzstatic.com/image/thumb/a/{w}x{h}bb.jpg","width":2400,"height":2400}}},
        {"id":"100002","type":"artists","href":"/v1/catalog/us/artists/100002","attributes":{"name":"Featured Artist"}}
    ]}"#;

    /// `GET /v1/catalog/us/songs/1440000001?include=artists`: the song, its artists related.
    const SONG_WITH_ARTISTS: &str = r#"{"data":[
        {"id":"1440000001","type":"songs","href":"/v1/catalog/us/songs/1440000001",
         "attributes":{"name":"Seed Song","artistName":"Main Artist & Featured Artist","durationInMillis":200000,
           "playParams":{"id":"1440000001","kind":"song"}},
         "relationships":{
           "albums":{"href":"/v1/catalog/us/songs/1440000001/albums","data":[{"id":"1440000000","type":"albums"}]},
           "artists":{"href":"/v1/catalog/us/songs/1440000001/artists","data":[
             {"id":"100001","type":"artists","href":"/v1/catalog/us/artists/100001","attributes":{"name":"Main Artist"}},
             {"id":"100002","type":"artists","href":"/v1/catalog/us/artists/100002"}]}}}
    ]}"#;

    /// `GET /v1/catalog/us/artists/100001/view/similar-artists?limit=10`.
    const SIMILAR: &str = r#"{"next":"/v1/catalog/us/artists/100001/view/similar-artists?offset=3",
        "attributes":{"title":"Similar Artists"},
        "data":[
          {"id":"200001","type":"artists","attributes":{"name":"Like One"}},
          {"id":"200002","type":"artists","attributes":{"name":"Like Two"}},
          {"id":"pl.abc","type":"playlists","attributes":{"name":"Not An Artist"}},
          {"id":"200003","type":"artists","attributes":{"name":"Like Three"}}]}"#;

    /// `GET /v1/catalog/us/artists/100001/view/top-songs?limit=10`: one song not playable in
    /// this storefront (no playParams) and a music video.
    const TOP_SONGS: &str = r#"{"next":"/v1/catalog/us/artists/100001/view/top-songs?offset=10",
        "attributes":{"title":"Top Songs"},
        "data":[
          {"id":"1440000001","type":"songs","attributes":{"name":"Seed Song","artistName":"Main Artist","albumName":"First",
             "durationInMillis":200000,"playParams":{"id":"1440000001","kind":"song"}}},
          {"id":"1440000002","type":"songs","attributes":{"name":"Big Hit","artistName":"Main Artist","albumName":"First",
             "durationInMillis":181000,"releaseDate":"2019-05-17","contentRating":"explicit",
             "playParams":{"id":"1440000002","kind":"song"}}},
          {"id":"1440000003","type":"songs","attributes":{"name":"Elsewhere Only","artistName":"Main Artist","durationInMillis":1}},
          {"id":"1440000004","type":"music-videos","attributes":{"name":"Big Hit (Video)","playParams":{"id":"1440000004","kind":"musicVideo"}}}]}"#;

    /// `GET /v1/catalog/us/artists/100001?views=top-songs`: the view inside the artist.
    const ARTIST_WITH_VIEW: &str = r#"{"data":[{"id":"100001","type":"artists","attributes":{"name":"Main Artist"},
        "views":{"top-songs":{"href":"/v1/catalog/us/artists/100001/view/top-songs","attributes":{"title":"Top Songs"},
          "data":[{"id":"1440000002","type":"songs","attributes":{"name":"Big Hit","artistName":"Main Artist",
             "durationInMillis":181000,"playParams":{"id":"1440000002","kind":"song"}}}]}}}]}"#;

    fn ids_of(artists: &[Artist]) -> Vec<&str> {
        artists.iter().map(|a| a.catalog_id.as_deref().unwrap_or("")).collect()
    }

    #[test]
    fn a_songs_artists_read_from_the_relationship_or_from_the_included_song() {
        let a = artists_body(SONG_ARTISTS).unwrap();
        assert_eq!(ids_of(&a), ["100001", "100002"], "the main artist first");
        assert_eq!(a[0].name, "Main Artist");
        assert_eq!(a[0].artwork.as_deref(), Some("https://is1-ssl.mzstatic.com/image/thumb/a/{w}x{h}bb.jpg"));
        assert_eq!(a[0].library_id, None);
        let b = artists_body(SONG_WITH_ARTISTS).unwrap();
        assert_eq!(ids_of(&b), ["100001", "100002"]);
        assert_eq!(b[1].name, "", "an identifier-only artist still has its id");
    }

    #[test]
    fn similar_artists_skip_whatever_is_not_an_artist() {
        let a = view_body(SIMILAR, "similar-artists", wire::artist).unwrap();
        assert_eq!(ids_of(&a), ["200001", "200002", "200003"]);
        assert_eq!(a[2].name, "Like Three");
    }

    #[test]
    fn top_songs_keep_unplayable_songs_unplayable_and_skip_videos() {
        let s = view_body(TOP_SONGS, "top-songs", wire::song).unwrap();
        let ids: Vec<Option<&str>> = s.iter().map(|s| s.catalog_id.as_deref()).collect();
        assert_eq!(ids, [Some("1440000001"), Some("1440000002"), None]);
        assert_eq!(s[1].name, "Big Hit");
        assert_eq!(s[1].artist, "Main Artist");
        assert_eq!(s[1].duration_ms, 181_000);
        assert_eq!(s[1].year, Some(2019));
        assert!(s[1].explicit);
        assert_eq!(s[2].name, "Elsewhere Only");
        // The same view carried inside an artist (`?views=top-songs`).
        let inside = view_body(ARTIST_WITH_VIEW, "top-songs", wire::song).unwrap();
        assert_eq!(inside.len(), 1);
        assert_eq!(inside[0].catalog_id.as_deref(), Some("1440000002"));
        // Another view asked of that artist is simply empty.
        assert!(view_body(ARTIST_WITH_VIEW, "similar-artists", wire::artist).unwrap().is_empty());
    }

    #[test]
    fn odd_answers_are_empty_or_an_error_never_a_panic() {
        assert!(artists_body("not json").is_err());
        assert!(view_body("<html>", "top-songs", wire::song).is_err());
        for body in [r#"{}"#, r#"{"data":null}"#, r#"{"data":{}}"#, r#"{"data":[]}"#, r#"{"data":[1,"x",null]}"#] {
            assert!(artists_body(body).unwrap().is_empty(), "{body}");
            assert!(view_body(body, "top-songs", wire::song).unwrap().is_empty(), "{body}");
            assert!(view_body(body, "similar-artists", wire::artist).unwrap().is_empty(), "{body}");
        }
        // A song with no id is no artist, and as a top song it cannot be played.
        let idless = r#"{"data":[{"type":"songs"}]}"#;
        assert!(artists_body(idless).unwrap().is_empty());
        assert!(view_body(idless, "similar-artists", wire::artist).unwrap().is_empty());
        assert!(view_body(idless, "top-songs", wire::song).unwrap().iter().all(|s| s.catalog_id.is_none()));
        // A song whose artists relationship is not there.
        assert!(artists_body(r#"{"data":[{"id":"1","type":"songs","attributes":{"name":"x"}}]}"#).unwrap().is_empty());
    }

    #[test]
    fn ids_that_could_become_path_segments_never_reach_a_url() {
        for bad in ["..", ".", "a/b", "", "100001?x=1"] {
            assert!(check_id(bad).is_err(), "{bad:?}");
        }
        assert!(check_id("100001").is_ok());
    }
}
