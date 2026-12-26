use std::collections::HashMap;

use anyhow::Result;
use rspotify::model::{CurrentPlaybackContext, CurrentUserQueue, PrivateUser};

use crate::state::{
    Album, Artist, Category, Context, Device, Item, ItemId, Lyrics, PlaybackUpdate, Playlist,
    PlaylistFolderItem, SearchResults, Show, Track, TrackId,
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
    BrowseCategoryPlaylists(String, Vec<Playlist>),
    UserPlaylists(Vec<Playlist>),
    CachedPlaylists(Vec<PlaylistFolderItem>),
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
