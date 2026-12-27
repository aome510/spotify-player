use anyhow::Result;
use rspotify::model::{CurrentPlaybackContext, CurrentUserQueue, PrivateUser};

use crate::state::{
    Album, Artist, Category, Context, Device, Item, ItemId, Lyrics, PlaybackUpdate, Playlist,
    SearchResults, Show, TrackId,
};

pub(super) enum ClientResponse {
    Done,
    CurrentPlayback(Option<Box<CurrentPlaybackContext>>),
    PlayerUpdated(PlaybackUpdate),
    PlaybackInvalidated(Result<()>),
    PlaybackNotFound(anyhow::Error),
    CurrentUser(Box<PrivateUser>),
    Devices(Vec<Device>),
    BrowseCategories(Vec<Category>),
    BrowseCategoryPlaylists {
        category_id: String,
        playlists: Vec<Playlist>,
    },
    UserPlaylists(Vec<Playlist>),
    UserSavedAlbums(Vec<Album>),
    UserSavedShows(Vec<Show>),
    UserFollowedArtists(Vec<Artist>),
    Context {
        uri: String,
        context: Box<Context>,
    },
    Search {
        query: String,
        result: Result<SearchResults>,
    },
    Lyrics {
        track_uri: String,
        lyrics: Option<Lyrics>,
    },
    #[cfg(feature = "image")]
    Thumbnail {
        url: String,
        image: image::DynamicImage,
    },
    CurrentUserQueue(Box<CurrentUserQueue>),
    PlaylistUpdated {
        playlist_uri: String,
        change: PlaylistChange,
    },
    AddedToLibrary(Box<Item>),
    DeletedFromLibrary(ItemId),
}

pub(super) enum PlaylistChange {
    // Removing existing occurrences succeeded even if the subsequent add failed.
    Invalidate(Result<()>),
    Removed(TrackId<'static>),
    Reordered {
        from: usize,
        to: usize,
        length: usize,
    },
}
