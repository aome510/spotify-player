use std::borrow::Cow;

/// formats a time duration into a "{minutes}:{seconds}" format
pub fn format_duration(duration: &chrono::Duration) -> String {
    let secs = duration.num_seconds();
    format!("{}:{:02}", secs / 60, secs % 60)
}

pub fn map_join<T, F>(v: &[T], f: F, sep: &str) -> String
where
    F: Fn(&T) -> &str,
{
    v.iter().map(f).fold(String::new(), |x, y| {
        if x.is_empty() {
            x + y
        } else {
            x + sep + y
        }
    })
}

pub fn get_track_album_image_url(track: &rspotify::model::FullTrack) -> Option<&str> {
    album_image_url(&track.album.images)
}

fn album_image_url(images: &[rspotify::model::Image]) -> Option<&str> {
    // Spotify can list video frames before the cover. Keep Spotify's order within each group.
    images
        .iter()
        .min_by_key(|image| match (image.width, image.height) {
            (Some(w), Some(h)) if w == h && w > 0 => 0,
            (None | Some(0), _) | (_, None | Some(0)) => 1,
            _ => 2,
        })
        .map(|image| image.url.as_str())
}

#[allow(dead_code)]
pub fn get_episode_show_image_url(episode: &rspotify::model::FullEpisode) -> Option<&str> {
    if episode.show.images.is_empty() {
        None
    } else {
        Some(&episode.show.images[0].url)
    }
}

pub fn parse_uri(uri: &str) -> Cow<'_, str> {
    let parts = uri.split(':').collect::<Vec<_>>();
    // The below URI probably has a format of `spotify:user:{user_id}:{type}:{id}`,
    // but `rspotify` library expects to receive an URI of format `spotify:{type}:{id}`.
    // We have to modify the URI to a corresponding format.
    // See: https://github.com/aome510/spotify-player/issues/57#issuecomment-1160868626
    if parts.len() == 5 {
        Cow::Owned([parts[0], parts[3], parts[4]].join(":"))
    } else {
        Cow::Borrowed(uri)
    }
}

#[cfg(feature = "fzf")]
use fuzzy_matcher::skim::SkimMatcherV2;

#[cfg(feature = "fzf")]
pub fn fuzzy_search_items<'a, T: std::fmt::Display>(items: &'a [T], query: &str) -> Vec<&'a T> {
    let matcher = SkimMatcherV2::default();
    let mut result = items
        .iter()
        .filter_map(|t| {
            matcher
                .fuzzy(&t.to_string(), query, false)
                .map(|(score, _)| (t, score))
        })
        .collect::<Vec<_>>();

    result.sort_by(|(_, a), (_, b)| b.cmp(a));
    result.into_iter().map(|(t, _)| t).collect::<Vec<_>>()
}

/// Get a list of items filtered by a search query.
pub fn filtered_items_from_query<'a, T: std::fmt::Display>(
    query: &str,
    items: &'a [T],
) -> Vec<&'a T> {
    let query = query.to_lowercase();

    #[cfg(feature = "fzf")]
    return fuzzy_search_items(items, &query);

    #[cfg(not(feature = "fzf"))]
    items
        .iter()
        .filter(|t| {
            if query.is_empty() {
                true
            } else {
                let t = t.to_string().to_lowercase();
                query
                    .split(' ')
                    .filter(|q| !q.is_empty())
                    .all(|q| t.contains(q))
            }
        })
        .collect::<Vec<_>>()
}

#[cfg(test)]
mod tests {
    use super::album_image_url;
    use rspotify::model::Image;

    fn image(url: &str, width: Option<u32>, height: Option<u32>) -> Image {
        Image {
            url: url.to_owned(),
            width,
            height,
        }
    }

    #[test]
    fn prefers_first_square_cover_over_video_frames_and_unknown_sizes() {
        let images = [
            image("frame", Some(1280), Some(720)),
            image("unknown", None, None),
            image("cover", Some(640), Some(640)),
            image("thumbnail", Some(64), Some(64)),
        ];
        assert_eq!(album_image_url(&images), Some("cover"));
    }

    #[test]
    fn falls_back_to_unknown_size_then_first_available_image() {
        let images = [
            image("frame", Some(1280), Some(720)),
            image("smaller-frame", Some(640), Some(360)),
            image("unknown", Some(640), None),
        ];
        assert_eq!(album_image_url(&images), Some("unknown"));
        assert_eq!(album_image_url(&images[..2]), Some("frame"));
        assert_eq!(album_image_url(&[]), None);
    }
}
