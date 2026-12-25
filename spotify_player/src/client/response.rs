use std::collections::HashMap;

use anyhow::Result;
use rspotify::model::{CurrentUserQueue, PrivateUser};

use crate::state::{
    Album, Artist, Category, Context, Device, Item, ItemId, Lyrics, Playlist, PlaylistFolderItem,
    SearchResults, Show, Track, TrackId,
};

pub(super) enum ClientResponse {
    Done,
    #[cfg(feature = "streaming")]
    SessionRestarted,
    CurrentUser(Box<PrivateUser>),
    Devices(Vec<Device>),
    BrowseCategories(Vec<Category>),
    BrowseCategoryPlaylists(String, Vec<Playlist>),
    UserPlaylists(Vec<PlaylistFolderItem>),
    UserSavedAlbums(Vec<Album>),
    UserSavedShows(Vec<Show>),
    UserFollowedArtists(Vec<Artist>),
    Context {
        uri: String,
        context: Box<Context>,
        saved_tracks: Option<(HashMap<String, Track>, tempfile::NamedTempFile)>,
    },
    Search(String, Result<SearchResults>),
    Lyrics(String, Option<Lyrics>),
    CurrentUserQueue(Box<CurrentUserQueue>),
    PlaylistUpdated(String, PlaylistChange),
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
