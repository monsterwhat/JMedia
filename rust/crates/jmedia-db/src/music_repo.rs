//! Music-database repositories: songs, albums, artists, genres, playlists.
//!
//! Port of the Panache queries in `SongService`, `PlaylistService`,
//! `AlbumLinkService`, `SongLinks`, `ArtworkService` and `SettingsController`
//! scanning helpers. All functions take the music `SqlitePool`.

use jmedia_core::genre;
use serde_json::{Value, json};
use sqlx::{FromRow, SqlitePool};

// ---------------------------------------------------------------- helpers

/// Local-time ISO-8601 timestamp with milliseconds (Jackson `LocalDateTime` shape).
pub fn now_local_iso() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string()
}

fn ids_json(ids: &[i64]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string())
}

/// `SongLinks.normalize`: trim + collapse whitespace + lowercase.
pub fn normalize_link_key(value: Option<&str>) -> String {
    let Some(v) = value else {
        return String::new();
    };
    let trimmed = v.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

// ---------------------------------------------------------------- songs

const SONG_SELECT: &str = "SELECT id, title, artist, album, album_artist, track_number, disc_number, date, \
    release_date, genre, lyrics, explicit, bpm, duration_seconds, musical_key, key_scale, gain_db, energy, \
    path, date_added, updated_at, size, last_modified, musicbrainz_id, artwork_path, album_id, artist_id \
    FROM song";

#[derive(Debug, Clone, FromRow, Default)]
pub struct SongRow {
    pub id: i64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: i64,
    pub disc_number: i64,
    pub date: Option<String>,
    pub release_date: Option<String>,
    pub genre: Option<String>,
    pub lyrics: Option<String>,
    pub explicit: bool,
    pub bpm: i64,
    pub duration_seconds: i64,
    pub musical_key: Option<String>,
    pub key_scale: Option<String>,
    pub gain_db: Option<f64>,
    pub energy: Option<f64>,
    pub path: Option<String>,
    pub date_added: Option<String>,
    pub updated_at: Option<String>,
    pub size: Option<i64>,
    pub last_modified: Option<i64>,
    pub musicbrainz_id: Option<String>,
    pub artwork_path: Option<String>,
    pub album_id: Option<i64>,
    pub artist_id: Option<i64>,
}

impl SongRow {
    pub fn is_flac(&self) -> bool {
        self.path
            .as_deref()
            .map(|p| p.to_lowercase().ends_with(".flac"))
            .unwrap_or(false)
    }

    pub fn has_artwork(&self) -> bool {
        self.artwork_path
            .as_deref()
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false)
    }

    /// Jackson serialization of the Java `Song` entity (lyrics/analysis/genres ignored,
    /// plus the `isFlac()` getter property `flac`).
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "artist": self.artist,
            "album": self.album,
            "albumArtist": self.album_artist,
            "trackNumber": self.track_number,
            "discNumber": self.disc_number,
            "date": self.date,
            "releaseDate": self.release_date,
            "genre": self.genre,
            "explicit": self.explicit,
            "bpm": self.bpm,
            "durationSeconds": self.duration_seconds,
            "musicalKey": self.musical_key,
            "keyScale": self.key_scale,
            "gainDb": self.gain_db,
            "energy": self.energy,
            "path": self.path,
            "dateAdded": self.date_added,
            "updatedAt": self.updated_at,
            "size": self.size,
            "lastModified": self.last_modified,
            "musicbrainzId": self.musicbrainz_id,
            "artworkPath": self.artwork_path,
            "albumId": self.album_id,
            "artistId": self.artist_id,
            "flac": self.is_flac(),
        })
    }
}

/// `SongListItem` projection (paginated list endpoints).
#[derive(Debug, Clone, FromRow, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SongListItem {
    pub id: i64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_seconds: i64,
    pub path: Option<String>,
    pub date_added: Option<String>,
    pub track_number: i64,
    pub album_id: Option<i64>,
}

/// `QueueSongView` record (queue UI projections).
#[derive(Debug, Clone, FromRow, serde::Serialize)]
pub struct QueueSongView {
    pub id: i64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub path: Option<String>,
}

pub async fn insert_song(pool: &SqlitePool, s: &SongRow) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO song (title, artist, album, album_artist, track_number, disc_number, date, release_date, \
         genre, lyrics, explicit, bpm, duration_seconds, musical_key, key_scale, gain_db, energy, path, \
         date_added, updated_at, size, last_modified, musicbrainz_id, artwork_path, album_id, artist_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, \
         ?21, ?22, ?23, ?24, ?25, ?26)",
    )
    .bind(&s.title)
    .bind(&s.artist)
    .bind(&s.album)
    .bind(&s.album_artist)
    .bind(s.track_number)
    .bind(s.disc_number)
    .bind(&s.date)
    .bind(&s.release_date)
    .bind(&s.genre)
    .bind(&s.lyrics)
    .bind(s.explicit)
    .bind(s.bpm)
    .bind(s.duration_seconds)
    .bind(&s.musical_key)
    .bind(&s.key_scale)
    .bind(s.gain_db)
    .bind(s.energy)
    .bind(&s.path)
    .bind(&s.date_added)
    .bind(&s.updated_at)
    .bind(s.size)
    .bind(s.last_modified)
    .bind(&s.musicbrainz_id)
    .bind(&s.artwork_path)
    .bind(s.album_id)
    .bind(s.artist_id)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn update_song(pool: &SqlitePool, s: &SongRow) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE song SET title = ?2, artist = ?3, album = ?4, album_artist = ?5, track_number = ?6, \
         disc_number = ?7, date = ?8, release_date = ?9, genre = ?10, lyrics = ?11, explicit = ?12, \
         bpm = ?13, duration_seconds = ?14, musical_key = ?15, key_scale = ?16, gain_db = ?17, \
         energy = ?18, path = ?19, date_added = ?20, updated_at = ?21, size = ?22, last_modified = ?23, \
         musicbrainz_id = ?24, artwork_path = ?25, album_id = ?26, artist_id = ?27 WHERE id = ?1",
    )
    .bind(s.id)
    .bind(&s.title)
    .bind(&s.artist)
    .bind(&s.album)
    .bind(&s.album_artist)
    .bind(s.track_number)
    .bind(s.disc_number)
    .bind(&s.date)
    .bind(&s.release_date)
    .bind(&s.genre)
    .bind(&s.lyrics)
    .bind(s.explicit)
    .bind(s.bpm)
    .bind(s.duration_seconds)
    .bind(&s.musical_key)
    .bind(&s.key_scale)
    .bind(s.gain_db)
    .bind(s.energy)
    .bind(&s.path)
    .bind(&s.date_added)
    .bind(&s.updated_at)
    .bind(s.size)
    .bind(s.last_modified)
    .bind(&s.musicbrainz_id)
    .bind(&s.artwork_path)
    .bind(s.album_id)
    .bind(s.artist_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// `SongLinks.link` + persist funnel: resolve album/artist ids, stamp `updatedAt`,
/// insert or update the row, then sync genre links.
pub async fn save_song(pool: &SqlitePool, song: &mut SongRow) -> Result<i64, sqlx::Error> {
    let (album_id, artist_id) = resolve_ids(
        pool,
        song.album.as_deref(),
        song.album_artist.as_deref(),
        song.artwork_path.as_deref(),
        song.release_date.as_deref(),
        song.artist.as_deref(),
    )
    .await?;
    song.album_id = Some(album_id);
    song.artist_id = Some(artist_id);
    song.updated_at = Some(now_local_iso());
    if song.id == 0 {
        song.id = insert_song(pool, song).await?;
    } else {
        update_song(pool, song).await?;
    }
    sync_song_genres(pool, song.id, song.genre.as_deref()).await?;
    Ok(song.id)
}

pub async fn find_song(pool: &SqlitePool, id: i64) -> Result<Option<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!("{SONG_SELECT} WHERE id = ?1")))
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn find_song_by_path(
    pool: &SqlitePool,
    path: &str,
) -> Result<Option<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE path = ?1 LIMIT 1"
    )))
    .bind(path)
    .fetch_optional(pool)
    .await
}

/// Outbound sync builder query: songs with a MusicBrainz id, optionally newer
/// than a sync timestamp and limited (ORDER BY id preserves DB order).
pub async fn list_songs_for_sync(
    pool: &SqlitePool,
    limit: i64,
    last_sync: Option<&str>,
) -> Result<Vec<SongRow>, sqlx::Error> {
    let mut sql = String::from(SONG_SELECT);
    sql.push_str(" WHERE musicbrainz_id IS NOT NULL");
    if last_sync.is_some() {
        sql.push_str(" AND updated_at > ?1");
    }
    sql.push_str(" ORDER BY id");
    if limit > 0 {
        sql.push_str(if last_sync.is_some() {
            " LIMIT ?2"
        } else {
            " LIMIT ?1"
        });
    }
    let mut q = sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(sql));
    if let Some(last) = last_sync {
        q = q.bind(last);
    }
    if limit > 0 {
        q = q.bind(limit);
    }
    q.fetch_all(pool).await
}

pub async fn find_song_by_musicbrainz_id(
    pool: &SqlitePool,
    musicbrainz_id: &str,
) -> Result<Option<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE musicbrainz_id = ?1 LIMIT 1"
    )))
    .bind(musicbrainz_id)
    .fetch_optional(pool)
    .await
}

pub async fn find_all_songs(pool: &SqlitePool) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!("{SONG_SELECT} ORDER BY id")))
        .fetch_all(pool)
        .await
}

/// Keyset-paginated song query for the one-time enrichment cache backfill.
pub async fn list_songs_after_id(
    pool: &SqlitePool,
    last_id: i64,
    limit: i64,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id > ?1 ORDER BY id LIMIT ?2"
    )))
    .bind(last_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn find_all_songs_excluding(
    pool: &SqlitePool,
    exclude_id: i64,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id != ?1 ORDER BY id"
    )))
    .bind(exclude_id)
    .fetch_all(pool)
    .await
}

/// Songs for the given ids, re-ordered to match the input list (unknown ids dropped).
pub async fn find_songs_by_ids(
    pool: &SqlitePool,
    ids: &[i64],
) -> Result<Vec<SongRow>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id IN (SELECT value FROM json_each(?1))"
    )))
    .bind(ids_json(ids))
    .fetch_all(pool)
    .await?;
    let mut map: std::collections::HashMap<i64, SongRow> =
        rows.into_iter().map(|s| (s.id, s)).collect();
    Ok(ids.iter().filter_map(|id| map.remove(id)).collect())
}

pub async fn count_songs(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM song")
        .fetch_one(pool)
        .await
}

pub async fn find_by_title_and_artist(
    pool: &SqlitePool,
    title: &str,
    artist: &str,
) -> Result<Option<SongRow>, sqlx::Error> {
    let trimmed_title = title.trim().to_lowercase();
    let trimmed_artist = artist.trim().to_lowercase();
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE LOWER(COALESCE(artist,'')) LIKE ?1 AND LOWER(COALESCE(title,'')) LIKE ?2 LIMIT 1"
    )))
    .bind(format!("%{trimmed_artist}%"))
    .bind(format!("%{trimmed_title}%"))
    .fetch_optional(pool)
    .await
}

pub async fn find_by_title_artist_and_duration(
    pool: &SqlitePool,
    title: &str,
    artist: &str,
    duration_seconds: i64,
) -> Result<Option<SongRow>, sqlx::Error> {
    let trimmed_title = title.trim().to_lowercase();
    let trimmed_artist = artist.trim().to_lowercase();
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE LOWER(COALESCE(artist,'')) LIKE ?1 AND LOWER(COALESCE(title,'')) LIKE ?2 \
         AND duration_seconds = ?3 LIMIT 1"
    )))
    .bind(format!("%{trimmed_artist}%"))
    .bind(format!("%{trimmed_title}%"))
    .bind(duration_seconds)
    .fetch_optional(pool)
    .await
}

pub async fn delete_song_row(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playlist_song WHERE song_id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM playback_history WHERE song_id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM song_genres WHERE song_id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM song_analysis WHERE song_id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM song WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// `SongService.findDuplicates`.
pub async fn find_duplicates(pool: &SqlitePool, song_id: i64) -> Result<Vec<SongRow>, sqlx::Error> {
    let Some(orig) = find_song(pool, song_id).await? else {
        return Ok(Vec::new());
    };
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id != ?1 AND LOWER(COALESCE(title,'')) = LOWER(?2) \
         AND LOWER(COALESCE(artist,'')) = LOWER(?3) AND duration_seconds = ?4"
    )))
    .bind(song_id)
    .bind(orig.title.as_deref().unwrap_or(""))
    .bind(orig.artist.as_deref().unwrap_or(""))
    .bind(orig.duration_seconds)
    .fetch_all(pool)
    .await
}

/// `SongService.findBestReplacement`: prefers main library files over `/import/`.
pub async fn find_best_replacement(
    pool: &SqlitePool,
    song_id: i64,
) -> Result<Option<SongRow>, sqlx::Error> {
    let dups = find_duplicates(pool, song_id).await?;
    Ok(dups.into_iter().min_by_key(|s| {
        if s.path.as_deref().unwrap_or("").contains("/import/") {
            1
        } else {
            0
        }
    }))
}

/// Paginated song list (search across title/artist/album/albumArtist/genre, A-Z letter).
pub async fn paginated_songs(
    pool: &SqlitePool,
    page: i64,
    limit: i64,
    search: &str,
    sort_by: &str,
    sort_dir: &str,
    letter: &str,
) -> Result<(Vec<SongListItem>, i64), sqlx::Error> {
    let page = page.max(1);
    let limit = limit.max(1);
    let offset = (page - 1) * limit;
    let search = search.trim();
    let like = format!("%{}%", search.to_lowercase());
    let letter = letter.trim().to_lowercase();
    let letter_char: String = if letter == "#" {
        "#".to_string()
    } else {
        letter.chars().take(1).collect()
    };
    let order_col = match sort_by {
        "title" => "COALESCE(s.title,'')",
        "artist" => "COALESCE(s.artist,'')",
        "duration" => "s.duration_seconds",
        _ => "COALESCE(s.date_added,'')",
    };
    let dir = if sort_dir.eq_ignore_ascii_case("desc") {
        "DESC"
    } else {
        "ASC"
    };

    let filter = "WHERE (?1 = '' OR (LOWER(COALESCE(s.title,'')) LIKE ?2 OR LOWER(COALESCE(s.artist,'')) LIKE ?2 \
         OR LOWER(COALESCE(s.album,'')) LIKE ?2 OR LOWER(COALESCE(s.album_artist,'')) LIKE ?2 \
         OR s.id IN (SELECT sg.song_id FROM song_genres sg WHERE LOWER(sg.genre_name) LIKE ?2))) \
         AND (?3 = '' OR CASE WHEN ?3 = '#' THEN COALESCE(LOWER(SUBSTR(COALESCE(s.title,''),1,1)),'') NOT BETWEEN 'a' AND 'z' \
              ELSE LOWER(SUBSTR(COALESCE(s.title,''),1,1)) = ?3 END)";

    let sql = format!(
        "SELECT s.id, s.title, s.artist, s.album, s.duration_seconds, s.path, s.date_added, s.track_number, s.album_id \
         FROM song s {filter} ORDER BY {order_col} {dir}, s.id ASC LIMIT ?4 OFFSET ?5"
    );
    let rows = sqlx::query_as::<_, SongListItem>(sqlx::AssertSqlSafe(sql))
        .bind(search)
        .bind(&like)
        .bind(&letter_char)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM song s {filter}"
    )))
    .bind(search)
    .bind(&like)
    .bind(&letter_char)
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}

/// `SongService.countByInitialLetter`: counts bucketed A-Z, everything else '#'.
pub async fn count_by_initial_letter(pool: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT LOWER(SUBSTR(COALESCE(title,''), 1, 1)) AS first, COUNT(*) FROM song \
         WHERE title IS NOT NULL GROUP BY first",
    )
    .fetch_all(pool)
    .await?;
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for (first, n) in rows {
        let bucket = if first.len() == 1 {
            let c = first.chars().next().unwrap_or(' ');
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase().to_string()
            } else {
                "#".to_string()
            }
        } else {
            "#".to_string()
        };
        *counts.entry(bucket).or_insert(0) += n;
    }
    Ok(counts.into_iter().collect())
}

/// Queue projection with optional search (title/artist), preserving input order.
pub async fn queue_page_views(
    pool: &SqlitePool,
    ids: &[i64],
    search: &str,
    offset: i64,
    limit: i64,
) -> Result<Vec<QueueSongView>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let search = search.trim().to_lowercase();
    let rows = sqlx::query_as::<_, QueueSongView>(
        "SELECT id, title, artist, path FROM song WHERE id IN (SELECT value FROM json_each(?1)) \
         AND (?2 = '' OR LOWER(COALESCE(title,'')) LIKE ?3 OR LOWER(COALESCE(artist,'')) LIKE ?3) \
         ORDER BY CASE WHEN ?2 = '' THEN 0 ELSE id END",
    )
    .bind(ids_json(ids))
    .bind(&search)
    .bind(format!("%{search}%"))
    .fetch_all(pool)
    .await?;
    let mut map: std::collections::HashMap<i64, QueueSongView> =
        rows.into_iter().map(|r| (r.id, r)).collect();
    let ordered: Vec<QueueSongView> = ids.iter().filter_map(|id| map.remove(id)).collect();
    let start = offset.max(0) as usize;
    let limit = limit.max(0) as usize;
    Ok(ordered.into_iter().skip(start).take(limit).collect())
}

pub async fn count_ids_with_search(
    pool: &SqlitePool,
    ids: &[i64],
    search: &str,
) -> Result<i64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let search = search.trim().to_lowercase();
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM song WHERE id IN (SELECT value FROM json_each(?1)) \
         AND (?2 = '' OR LOWER(COALESCE(title,'')) LIKE ?3 OR LOWER(COALESCE(artist,'')) LIKE ?3)",
    )
    .bind(ids_json(ids))
    .bind(&search)
    .bind(format!("%{search}%"))
    .fetch_one(pool)
    .await
}

// ---------------------------------------------------------------- albums / artists

#[derive(Debug, Clone, FromRow)]
pub struct AlbumRow {
    pub id: i64,
    pub name: String,
    pub artist: String,
    pub name_key: String,
    pub artist_key: String,
    pub artwork_path: Option<String>,
    pub release_date: Option<String>,
}

#[derive(Debug, Clone, FromRow, serde::Serialize)]
pub struct AlbumCard {
    pub id: i64,
    pub name: String,
    pub artist: String,
    pub first_song_id: Option<i64>,
    pub song_count: i64,
    pub release_date: Option<String>,
}

impl AlbumCard {
    /// First four characters of the release date, for the grid meta line.
    pub fn year(&self) -> String {
        self.release_date
            .as_deref()
            .filter(|d| d.chars().count() >= 4)
            .map(|d| d.chars().take(4).collect())
            .unwrap_or_default()
    }

    /// `AlbumAPI.AlbumOption` JSON.
    pub fn to_option_json(&self) -> Value {
        json!({
            "id": self.id,
            "album": self.name,
            "albumArtist": self.artist,
            "firstSongId": self.first_song_id,
            "songCount": self.song_count,
            "year": self.year(),
        })
    }
}

pub async fn find_album(pool: &SqlitePool, id: i64) -> Result<Option<AlbumRow>, sqlx::Error> {
    sqlx::query_as::<_, AlbumRow>(
        "SELECT id, name, artist, name_key, artist_key, artwork_path, release_date FROM album WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// Resolve (creating when needed) the album id (`SongLinks.albumIdFor`).
pub async fn ensure_album(
    pool: &SqlitePool,
    name: &str,
    artist: &str,
    artwork: Option<&str>,
    release_date: Option<&str>,
) -> Result<i64, sqlx::Error> {
    let name_key = normalize_link_key(Some(name));
    let artist_key = normalize_link_key(Some(artist));
    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM album WHERE name_key = ?1 AND artist_key = ?2 LIMIT 1",
    )
    .bind(&name_key)
    .bind(&artist_key)
    .fetch_optional(pool)
    .await?
    {
        // Backfill artwork / release date when previously blank.
        sqlx::query(
            "UPDATE album SET artwork_path = COALESCE(NULLIF(artwork_path,''), ?2), \
             release_date = COALESCE(NULLIF(release_date,''), ?3) WHERE id = ?1",
        )
        .bind(id)
        .bind(artwork.filter(|v| !v.trim().is_empty()))
        .bind(release_date.filter(|v| !v.trim().is_empty()))
        .execute(pool)
        .await?;
        return Ok(id);
    }
    let res = sqlx::query(
        "INSERT OR IGNORE INTO album (name, artist, name_key, artist_key, artwork_path, release_date) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(name)
    .bind(artist)
    .bind(&name_key)
    .bind(&artist_key)
    .bind(artwork.filter(|v| !v.trim().is_empty()))
    .bind(release_date.filter(|v| !v.trim().is_empty()))
    .execute(pool)
    .await?;
    if res.last_insert_rowid() > 0 && res.rows_affected() > 0 {
        return Ok(res.last_insert_rowid());
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT id FROM album WHERE name_key = ?1 AND artist_key = ?2 LIMIT 1",
    )
    .bind(&name_key)
    .bind(&artist_key)
    .fetch_one(pool)
    .await
}

pub async fn ensure_artist(pool: &SqlitePool, name: &str) -> Result<i64, sqlx::Error> {
    let name_key = normalize_link_key(Some(name));
    if let Some(id) =
        sqlx::query_scalar::<_, i64>("SELECT id FROM artist WHERE name_key = ?1 LIMIT 1")
            .bind(&name_key)
            .fetch_optional(pool)
            .await?
    {
        return Ok(id);
    }
    let res = sqlx::query("INSERT OR IGNORE INTO artist (name, name_key) VALUES (?1, ?2)")
        .bind(name)
        .bind(&name_key)
        .execute(pool)
        .await?;
    if res.rows_affected() > 0 {
        return Ok(res.last_insert_rowid());
    }
    sqlx::query_scalar::<_, i64>("SELECT id FROM artist WHERE name_key = ?1 LIMIT 1")
        .bind(&name_key)
        .fetch_one(pool)
        .await
}

/// `SongLinks.resolveIds` → `(album_id, artist_id)`.
pub async fn resolve_ids(
    pool: &SqlitePool,
    album: Option<&str>,
    album_artist: Option<&str>,
    artwork: Option<&str>,
    release_date: Option<&str>,
    artist: Option<&str>,
) -> Result<(i64, i64), sqlx::Error> {
    let album_name = album
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("Unknown Album");
    let album_artist_value = album_artist.map(str::trim).unwrap_or("");
    let album_id =
        ensure_album(pool, album_name, album_artist_value, artwork, release_date).await?;
    let artist_name = artist
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("Unknown Artist");
    let artist_id = ensure_artist(pool, artist_name).await?;
    Ok((album_id, artist_id))
}

pub async fn paginated_albums(
    pool: &SqlitePool,
    page: i64,
    limit: i64,
    search: &str,
    sort_by: &str,
    sort_dir: &str,
) -> Result<(Vec<AlbumCard>, i64), sqlx::Error> {
    let page = page.max(1);
    let limit = limit.max(1);
    let offset = (page - 1) * limit;
    let like = if search.trim().is_empty() {
        "%%".to_string()
    } else {
        format!("%{}%", search.trim().to_lowercase())
    };
    let order = match sort_by {
        "artist" => "LOWER(a.artist)",
        "year" => "MAX(s.release_date)",
        "songCount" => "COUNT(s.id)",
        _ => "LOWER(a.name)",
    };
    let dir = if sort_dir.eq_ignore_ascii_case("desc") {
        "DESC"
    } else {
        "ASC"
    };
    let sql = format!(
        "SELECT a.id AS id, a.name AS name, a.artist AS artist, MIN(s.id) AS first_song_id, \
         COUNT(s.id) AS song_count, MAX(s.release_date) AS release_date \
         FROM album a JOIN song s ON s.album_id = a.id \
         WHERE (LOWER(a.name) LIKE ?1 OR LOWER(a.artist) LIKE ?1) \
         GROUP BY a.id, a.name, a.artist ORDER BY {order} {dir} LIMIT ?2 OFFSET ?3"
    );
    let rows = sqlx::query_as::<_, AlbumCard>(sqlx::AssertSqlSafe(sql))
        .bind(&like)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM album a WHERE LOWER(a.name) LIKE ?1 OR LOWER(a.artist) LIKE ?1",
    )
    .bind(&like)
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}

pub async fn find_song_ids_by_album_id(
    pool: &SqlitePool,
    album_id: i64,
) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM song WHERE album_id = ?1 ORDER BY disc_number, track_number, COALESCE(title,'')")
        .bind(album_id)
        .fetch_all(pool)
        .await
}

pub async fn find_song_ids_by_album_name(
    pool: &SqlitePool,
    album: &str,
    album_artist: Option<&str>,
) -> Result<Vec<i64>, sqlx::Error> {
    if album.trim().is_empty() {
        return Ok(Vec::new());
    }
    let artist = album_artist.unwrap_or("").trim();
    if artist.is_empty() {
        sqlx::query_scalar(
            "SELECT id FROM song WHERE LOWER(COALESCE(album,'')) = LOWER(?1) \
             ORDER BY disc_number, track_number, COALESCE(title,'')",
        )
        .bind(album)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_scalar(
            "SELECT id FROM song WHERE LOWER(COALESCE(album,'')) = LOWER(?1) \
             AND LOWER(COALESCE(album_artist,'')) = LOWER(?2) \
             ORDER BY disc_number, track_number, COALESCE(title,'')",
        )
        .bind(album)
        .bind(artist)
        .fetch_all(pool)
        .await
    }
}

/// `AlbumLinkService.backfill`: link songs missing album_id/artist_id.
pub async fn backfill_album_links(
    pool: &SqlitePool,
    batch_size: i64,
) -> Result<Value, sqlx::Error> {
    let batch = batch_size.clamp(50, 1000);
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM song")
        .fetch_one(pool)
        .await?;
    let mut linked: i64 = 0;
    loop {
        let songs = sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
            "{SONG_SELECT} WHERE album_id IS NULL OR artist_id IS NULL ORDER BY id LIMIT ?1"
        )))
        .bind(batch)
        .fetch_all(pool)
        .await?;
        if songs.is_empty() {
            break;
        }
        for song in &songs {
            let (album_id, artist_id) = resolve_ids(
                pool,
                song.album.as_deref(),
                song.album_artist.as_deref(),
                song.artwork_path.as_deref(),
                song.release_date.as_deref(),
                song.artist.as_deref(),
            )
            .await?;
            sqlx::query("UPDATE song SET album_id = ?2, artist_id = ?3 WHERE id = ?1")
                .bind(song.id)
                .bind(album_id)
                .bind(artist_id)
                .execute(pool)
                .await?;
        }
        linked += songs.len() as i64;
    }
    let albums: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM album")
        .fetch_one(pool)
        .await?;
    let artists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artist")
        .fetch_one(pool)
        .await?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM song WHERE album_id IS NULL OR artist_id IS NULL")
            .fetch_one(pool)
            .await?;
    Ok(json!({
        "songs": total,
        "linked": linked,
        "albums": albums,
        "artists": artists,
        "unlinkedRemaining": remaining,
    }))
}

/// `AlbumLinkService.cleanupEmpty`.
pub async fn cleanup_empty_albums(pool: &SqlitePool) -> Result<Value, sqlx::Error> {
    let albums = sqlx::query(
        "DELETE FROM album WHERE id NOT IN (SELECT album_id FROM song WHERE album_id IS NOT NULL)",
    )
    .execute(pool)
    .await?
    .rows_affected();
    let artists = sqlx::query("DELETE FROM artist WHERE id NOT IN (SELECT artist_id FROM song WHERE artist_id IS NOT NULL)")
        .execute(pool)
        .await?
        .rows_affected();
    Ok(json!({ "albumsDeleted": albums, "artistsDeleted": artists }))
}

// ---------------------------------------------------------------- genres

#[derive(Debug, Clone, FromRow, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GenreCount {
    #[serde(skip)]
    pub genre_key: String,
    pub genre_name: String,
    #[serde(skip)]
    pub song_count: i64,
}

/// Re-resolve the raw genre into `song_genres` rows (idempotent).
pub async fn sync_song_genres(
    pool: &SqlitePool,
    song_id: i64,
    raw_genre: Option<&str>,
) -> Result<(), sqlx::Error> {
    let resolved = genre::resolve_all(raw_genre.unwrap_or(""));
    let existing: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT genre_key, genre_name, sort_order FROM song_genres WHERE song_id = ?1 ORDER BY sort_order",
    )
    .bind(song_id)
    .fetch_all(pool)
    .await?;
    let same = existing.len() == resolved.len()
        && existing
            .iter()
            .zip(resolved.iter())
            .all(|((k, n, _), g)| *k == g.key && *n == g.name);
    if same {
        return Ok(());
    }
    sqlx::query("DELETE FROM song_genres WHERE song_id = ?1")
        .bind(song_id)
        .execute(pool)
        .await?;
    for (i, g) in resolved.iter().enumerate() {
        sqlx::query("INSERT OR IGNORE INTO song_genres (song_id, genre_key, genre_name, sort_order) VALUES (?1, ?2, ?3, ?4)")
            .bind(song_id)
            .bind(&g.key)
            .bind(&g.name)
            .bind(i as i64)
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub async fn get_genre_counts(pool: &SqlitePool) -> Result<Vec<GenreCount>, sqlx::Error> {
    sqlx::query_as::<_, GenreCount>(
        "SELECT genre_key, genre_name, COUNT(DISTINCT song_id) AS song_count FROM song_genres \
         GROUP BY genre_key, genre_name ORDER BY genre_name",
    )
    .fetch_all(pool)
    .await
}

pub async fn count_distinct_songs_for_genre_keys(
    pool: &SqlitePool,
    keys: &[String],
) -> Result<i64, sqlx::Error> {
    if keys.is_empty() {
        return Ok(0);
    }
    let payload = serde_json::to_string(keys).unwrap_or_else(|_| "[]".to_string());
    sqlx::query_scalar("SELECT COUNT(DISTINCT song_id) FROM song_genres WHERE genre_key IN (SELECT value FROM json_each(?1))")
        .bind(payload)
        .fetch_one(pool)
        .await
}

pub async fn find_song_ids_by_genre_key(
    pool: &SqlitePool,
    genre_key: &str,
) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT DISTINCT song_id FROM song_genres WHERE genre_key = ?1")
        .bind(genre_key)
        .fetch_all(pool)
        .await
}

pub async fn find_song_ids_by_genre_keys(
    pool: &SqlitePool,
    keys: &[String],
) -> Result<Vec<i64>, sqlx::Error> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let payload = serde_json::to_string(keys).unwrap_or_else(|_| "[]".to_string());
    sqlx::query_scalar(
        "SELECT DISTINCT song_id FROM song_genres WHERE genre_key IN (SELECT value FROM json_each(?1))",
    )
    .bind(payload)
    .fetch_all(pool)
    .await
}

/// Smart Shuffle candidates: songs in `pool_ids` with the given genre key and BPM
/// window, excluding `exclude_ids`, ordered by BPM distance then random.
pub async fn find_candidates_by_genre_and_bpm(
    pool: &SqlitePool,
    genre_key: &str,
    current_bpm: i64,
    bpm_tolerance: i64,
    exclude_ids: &[i64],
    pool_ids: &[i64],
    max_candidates: i64,
) -> Result<Vec<SongRow>, sqlx::Error> {
    let min_bpm = current_bpm - bpm_tolerance;
    let max_bpm = current_bpm + bpm_tolerance;
    let rows = sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id IN (SELECT value FROM json_each(?1)) \
         AND id NOT IN (SELECT value FROM json_each(?2)) \
         AND id IN (SELECT song_id FROM song_genres WHERE genre_key = ?3) \
         AND bpm >= ?4 AND bpm <= ?5 \
         ORDER BY ABS(bpm - ?6), RANDOM() LIMIT ?7"
    )))
    .bind(ids_json(pool_ids))
    .bind(ids_json(exclude_ids))
    .bind(genre_key)
    .bind(min_bpm)
    .bind(max_bpm)
    .bind(current_bpm)
    .bind(max_candidates)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Fallback when no BPM match: genre-only random candidates.
pub async fn find_candidates_by_genre(
    pool: &SqlitePool,
    genre_key: &str,
    exclude_ids: &[i64],
    pool_ids: &[i64],
    max_candidates: i64,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id IN (SELECT value FROM json_each(?1)) \
         AND id NOT IN (SELECT value FROM json_each(?2)) \
         AND id IN (SELECT song_id FROM song_genres WHERE genre_key = ?3) \
         ORDER BY RANDOM() LIMIT ?4"
    )))
    .bind(ids_json(pool_ids))
    .bind(ids_json(exclude_ids))
    .bind(genre_key)
    .bind(max_candidates)
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------- playlists

#[derive(Debug, Clone, FromRow)]
pub struct PlaylistRow {
    pub id: i64,
    pub name: Option<String>,
    pub description: Option<String>,
    pub original_link: Option<String>,
    pub profile_id: Option<i64>,
    pub is_global: bool,
}

impl PlaylistRow {
    /// Java `Playlist` entity JSON (`songs` ignored, `containsSong` transient false).
    pub fn to_json(&self, song_count: Option<i64>) -> Value {
        let mut v = json!({
            "id": self.id,
            "name": self.name,
            "description": self.description,
            "originalLink": self.original_link,
            "profileId": self.profile_id,
            "isGlobal": self.is_global,
            "containsSong": false,
        });
        if let Some(c) = song_count
            && let Some(obj) = v.as_object_mut()
        {
            obj.insert("songCount".to_string(), json!(c));
        }
        v
    }
}

const PLAYLIST_SELECT: &str =
    "SELECT id, name, description, original_link, profile_id, is_global FROM playlist";

pub async fn find_playlist(pool: &SqlitePool, id: i64) -> Result<Option<PlaylistRow>, sqlx::Error> {
    sqlx::query_as::<_, PlaylistRow>(sqlx::AssertSqlSafe(format!(
        "{PLAYLIST_SELECT} WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn create_playlist(
    pool: &SqlitePool,
    name: &str,
    description: Option<&str>,
    original_link: Option<&str>,
    profile_id: Option<i64>,
    is_global: bool,
) -> Result<PlaylistRow, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO playlist (name, description, original_link, profile_id, is_global) VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(name)
    .bind(description)
    .bind(original_link)
    .bind(profile_id)
    .bind(is_global)
    .execute(pool)
    .await?;
    let id = res.last_insert_rowid();
    Ok(PlaylistRow {
        id,
        name: Some(name.to_string()),
        description: description.map(str::to_string),
        original_link: original_link.map(str::to_string),
        profile_id,
        is_global,
    })
}

pub async fn update_playlist(
    pool: &SqlitePool,
    id: i64,
    name: Option<&str>,
    description: Option<&str>,
    is_global: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE playlist SET name = ?2, description = ?3, is_global = ?4 WHERE id = ?1")
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(is_global)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_playlist_global(
    pool: &SqlitePool,
    id: i64,
    is_global: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE playlist SET is_global = ?2 WHERE id = ?1")
        .bind(id)
        .bind(is_global)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_playlist_row(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playlist_song WHERE playlist_id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM playlist WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Playlists visible to a profile (`profile_id = ? OR is_global = 1`), minus hidden ids.
pub async fn list_playlists_for_profile(
    pool: &SqlitePool,
    profile_id: i64,
    hidden_ids: &[i64],
) -> Result<Vec<PlaylistRow>, sqlx::Error> {
    let rows = sqlx::query_as::<_, PlaylistRow>(sqlx::AssertSqlSafe(format!(
        "{PLAYLIST_SELECT} WHERE profile_id = ?1 OR is_global = 1 ORDER BY id"
    )))
    .bind(profile_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|p| !hidden_ids.contains(&p.id))
        .collect())
}

pub async fn count_playlist_songs(pool: &SqlitePool, playlist_id: i64) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM playlist_song WHERE playlist_id = ?1")
        .bind(playlist_id)
        .fetch_one(pool)
        .await
}

/// Songs of a playlist in insertion order.
pub async fn playlist_songs(
    pool: &SqlitePool,
    playlist_id: i64,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id IN (SELECT song_id FROM playlist_song WHERE playlist_id = ?1) ORDER BY rowid"
    )))
    .bind(playlist_id)
    .fetch_all(pool)
    .await
}

pub async fn playlist_song_ids(
    pool: &SqlitePool,
    playlist_id: i64,
) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT song_id FROM playlist_song WHERE playlist_id = ?1 ORDER BY rowid")
        .bind(playlist_id)
        .fetch_all(pool)
        .await
}

pub async fn playlist_contains_song(
    pool: &SqlitePool,
    playlist_id: i64,
    song_id: i64,
) -> Result<bool, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM playlist_song WHERE playlist_id = ?1 AND song_id = ?2",
    )
    .bind(playlist_id)
    .bind(song_id)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

pub async fn add_song_to_playlist(
    pool: &SqlitePool,
    playlist_id: i64,
    song_id: i64,
) -> Result<bool, sqlx::Error> {
    let res =
        sqlx::query("INSERT OR IGNORE INTO playlist_song (playlist_id, song_id) VALUES (?1, ?2)")
            .bind(playlist_id)
            .bind(song_id)
            .execute(pool)
            .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn remove_song_from_playlist(
    pool: &SqlitePool,
    playlist_id: i64,
    song_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playlist_song WHERE playlist_id = ?1 AND song_id = ?2")
        .bind(playlist_id)
        .bind(song_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn playlist_first_song_id(
    pool: &SqlitePool,
    playlist_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT song_id FROM playlist_song WHERE playlist_id = ?1 ORDER BY song_id LIMIT 1",
    )
    .bind(playlist_id)
    .fetch_optional(pool)
    .await
}

pub async fn clear_all_playlist_songs(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playlist_song")
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn remove_song_from_all_playlists(
    pool: &SqlitePool,
    song_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playlist_song WHERE song_id = ?1")
        .bind(song_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn replace_song_in_all_playlists(
    pool: &SqlitePool,
    old_song_id: i64,
    new_song_id: i64,
) -> Result<(), sqlx::Error> {
    let playlist_ids: Vec<i64> =
        sqlx::query_scalar("SELECT playlist_id FROM playlist_song WHERE song_id = ?1")
            .bind(old_song_id)
            .fetch_all(pool)
            .await?;
    for pid in playlist_ids {
        sqlx::query("DELETE FROM playlist_song WHERE playlist_id = ?1 AND song_id = ?2")
            .bind(pid)
            .bind(old_song_id)
            .execute(pool)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO playlist_song (playlist_id, song_id) VALUES (?1, ?2)")
            .bind(pid)
            .bind(new_song_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// `PlaylistService.findSongsByPlaylist` projection (search/letter/sort).
#[allow(clippy::too_many_arguments)]
pub async fn paginated_playlist_songs(
    pool: &SqlitePool,
    playlist_id: i64,
    page: i64,
    limit: i64,
    search: &str,
    sort_by: &str,
    sort_dir: &str,
    letter: &str,
) -> Result<(Vec<SongListItem>, i64), sqlx::Error> {
    let page = page.max(1);
    let limit = limit.max(1);
    let offset = (page - 1) * limit;
    let search = search.trim();
    let like = format!("%{}%", search.to_lowercase());
    let letter = letter.trim().to_lowercase();
    let letter_char: String = if letter == "#" {
        "#".to_string()
    } else {
        letter.chars().take(1).collect()
    };
    let order_col = match sort_by {
        "title" => "COALESCE(s.title,'')",
        "artist" => "COALESCE(s.artist,'')",
        "duration" => "s.duration_seconds",
        _ => "COALESCE(s.date_added,'')",
    };
    let dir = if sort_dir.eq_ignore_ascii_case("desc") {
        "DESC"
    } else {
        "ASC"
    };
    let filter = "WHERE s.id IN (SELECT song_id FROM playlist_song WHERE playlist_id = ?1) \
         AND (?2 = '' OR (LOWER(COALESCE(s.title,'')) LIKE ?3 OR LOWER(COALESCE(s.artist,'')) LIKE ?3 \
             OR LOWER(COALESCE(s.album,'')) LIKE ?3 OR LOWER(COALESCE(s.album_artist,'')) LIKE ?3)) \
         AND (?4 = '' OR CASE WHEN ?4 = '#' THEN COALESCE(LOWER(SUBSTR(COALESCE(s.title,''),1,1)),'') NOT BETWEEN 'a' AND 'z' \
              ELSE LOWER(SUBSTR(COALESCE(s.title,''),1,1)) = ?4 END)";
    let sql = format!(
        "SELECT s.id, s.title, s.artist, s.album, s.duration_seconds, s.path, s.date_added, s.track_number, s.album_id \
         FROM song s {filter} ORDER BY {order_col} {dir}, s.id ASC LIMIT ?5 OFFSET ?6"
    );
    let rows = sqlx::query_as::<_, SongListItem>(sqlx::AssertSqlSafe(sql))
        .bind(playlist_id)
        .bind(search)
        .bind(&like)
        .bind(&letter_char)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM song s {filter}"
    )))
    .bind(playlist_id)
    .bind(search)
    .bind(&like)
    .bind(&letter_char)
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}

/// `PlaylistService.findPlaylists` (paginated: id, name, song count).
pub async fn paginated_playlists(
    pool: &SqlitePool,
    profile_id: i64,
    page: i64,
    limit: i64,
    search: &str,
) -> Result<(Vec<(i64, Option<String>, i64)>, i64), sqlx::Error> {
    let page = page.max(1);
    let limit = limit.max(1);
    let offset = (page - 1) * limit;
    let search = search.trim().to_lowercase();
    let like = format!("%{search}%");
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM playlist p WHERE (p.profile_id = ?1 OR p.is_global = 1) \
         AND (?2 = '' OR LOWER(COALESCE(p.name,'')) LIKE ?3)",
    )
    .bind(profile_id)
    .bind(&search)
    .bind(&like)
    .fetch_one(pool)
    .await?;
    let rows: Vec<(i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT p.id, p.name, (SELECT COUNT(*) FROM playlist_song ps WHERE ps.playlist_id = p.id) \
         FROM playlist p WHERE (p.profile_id = ?1 OR p.is_global = 1) \
         AND (?2 = '' OR LOWER(COALESCE(p.name,'')) LIKE ?3) \
         ORDER BY LOWER(COALESCE(p.name,'')) LIMIT ?4 OFFSET ?5",
    )
    .bind(profile_id)
    .bind(&search)
    .bind(&like)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((rows, total))
}

/// Delete a song with playlist-preserving duplicate replacement
/// (`SongService.deleteWithPlaylistPreservation`).
pub async fn delete_song_with_preservation(
    pool: &SqlitePool,
    song: &SongRow,
) -> Result<(), sqlx::Error> {
    let replacement = find_best_replacement(pool, song.id).await?;
    match replacement {
        Some(rep) => {
            replace_song_in_all_playlists(pool, song.id, rep.id).await?;
            sqlx::query("UPDATE playback_history SET song_id = ?2 WHERE song_id = ?1")
                .bind(song.id)
                .bind(rep.id)
                .execute(pool)
                .await?;
        }
        None => {
            remove_song_from_all_playlists(pool, song.id).await?;
            sqlx::query("DELETE FROM playback_history WHERE song_id = ?1")
                .bind(song.id)
                .execute(pool)
                .await?;
        }
    }
    delete_song_row(pool, song.id).await
}

// ---------------------------------------------------------------- enrichment cache

pub async fn find_enrichment_by_cache_key(
    pool: &SqlitePool,
    cache_key: &str,
) -> Result<
    Option<(
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    )>,
    sqlx::Error,
> {
    sqlx::query_as(
        "SELECT cache_key, artist, title, album, genre, release_date, bpm, artwork_path, artwork_source \
         FROM song_enrichment WHERE cache_key = ?1 LIMIT 1",
    )
    .bind(cache_key)
    .fetch_optional(pool)
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn save_enrichment(
    pool: &SqlitePool,
    cache_key: &str,
    artist: Option<&str>,
    title: Option<&str>,
    album: Option<&str>,
    genre: Option<&str>,
    release_date: Option<&str>,
    bpm: i64,
    artwork_path: Option<&str>,
) -> Result<(), sqlx::Error> {
    let now = now_local_iso();
    sqlx::query(
        "INSERT INTO song_enrichment (cache_key, artist, title, album, genre, release_date, bpm, artwork_path, enriched_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9) \
         ON CONFLICT (cache_key) DO UPDATE SET artist = excluded.artist, title = excluded.title, album = excluded.album, \
         genre = excluded.genre, release_date = excluded.release_date, bpm = excluded.bpm, \
         artwork_path = excluded.artwork_path, updated_at = excluded.updated_at",
    )
    .bind(cache_key)
    .bind(artist)
    .bind(title)
    .bind(album)
    .bind(genre)
    .bind(release_date)
    .bind(bpm)
    .bind(artwork_path)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// `SongEnrichmentService.applyToSong` key normalisation: `artist :: title`.
pub fn enrichment_cache_key(artist: Option<&str>, title: Option<&str>) -> String {
    let norm = |v: Option<&str>| -> String {
        v.unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    format!("{} :: {}", norm(artist), norm(title))
}

// ---------------------------------------------------------------- UI query helpers

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GenreRow {
    pub genre_key: String,
    pub genre_name: String,
    pub song_count: i64,
}

impl GenreRow {
    pub fn to_card_json(&self) -> serde_json::Value {
        json!({ "name": self.genre_name, "songCount": self.song_count })
    }
}

/// `SongService.findGenres` (paginated, searchable).
pub async fn paginated_genres(
    pool: &SqlitePool,
    page: i64,
    limit: i64,
    search: &str,
) -> Result<(Vec<GenreRow>, i64), sqlx::Error> {
    let page = page.max(1);
    let limit = limit.max(1);
    let offset = (page - 1) * limit;
    let search = search.trim().to_lowercase();
    let like = format!("%{search}%");
    let rows = sqlx::query_as::<_, GenreRow>(
        "SELECT MIN(genre_key) AS genre_key, genre_name, COUNT(DISTINCT song_id) AS song_count \
         FROM song_genres WHERE (?1 = '' OR LOWER(genre_name) LIKE ?2) \
         GROUP BY genre_name ORDER BY genre_name LIMIT ?3 OFFSET ?4",
    )
    .bind(&search)
    .bind(&like)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT genre_name) FROM song_genres WHERE (?1 = '' OR LOWER(genre_name) LIKE ?2)",
    )
    .bind(&search)
    .bind(&like)
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}

fn song_list_order(
    sort_by: &str,
    sort_dir: &str,
    default_col: &'static str,
) -> (&'static str, &'static str) {
    let col = match sort_by {
        "title" => "COALESCE(s.title,'')",
        "artist" => "COALESCE(s.artist,'')",
        "album" => "COALESCE(s.album,'')",
        "duration" => "s.duration_seconds",
        _ => default_col,
    };
    let dir = if sort_dir.eq_ignore_ascii_case("desc") {
        "DESC"
    } else {
        "ASC"
    };
    (col, dir)
}

/// Songs in any of the given canonical genre keys (genre-family drill-down).
pub async fn songs_by_genre_keys(
    pool: &SqlitePool,
    keys: &[String],
    page: i64,
    limit: i64,
    sort_by: &str,
    sort_dir: &str,
) -> Result<(Vec<SongListItem>, i64), sqlx::Error> {
    if keys.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let page = page.max(1);
    let limit = limit.max(1);
    let offset = (page - 1) * limit;
    let payload = serde_json::to_string(keys).unwrap_or_else(|_| "[]".to_string());
    let (col, dir) = song_list_order(sort_by, sort_dir, "COALESCE(s.title,'')");
    let sql = format!(
        "SELECT DISTINCT s.id, s.title, s.artist, s.album, s.duration_seconds, s.path, s.date_added, \
         s.track_number, s.album_id FROM song s JOIN song_genres sg ON sg.song_id = s.id \
         WHERE sg.genre_key IN (SELECT value FROM json_each(?1)) ORDER BY {col} {dir}, s.id ASC LIMIT ?2 OFFSET ?3"
    );
    let rows = sqlx::query_as::<_, SongListItem>(sqlx::AssertSqlSafe(sql))
        .bind(&payload)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT song_id) FROM song_genres WHERE genre_key IN (SELECT value FROM json_each(?1))",
    )
    .bind(&payload)
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}

/// Songs of one canonical genre key (`SongService.findSongsByGenre`).
pub async fn songs_by_genre_key(
    pool: &SqlitePool,
    genre_key: &str,
    page: i64,
    limit: i64,
    sort_by: &str,
    sort_dir: &str,
) -> Result<(Vec<SongListItem>, i64), sqlx::Error> {
    songs_by_genre_keys(
        pool,
        &[genre_key.to_string()],
        page,
        limit,
        sort_by,
        sort_dir,
    )
    .await
}

/// Songs whose artist or album artist matches the lowercase name.
pub async fn find_songs_by_artist_name(
    pool: &SqlitePool,
    artist_lower: &str,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE LOWER(COALESCE(artist,'')) = ?1 OR LOWER(COALESCE(album_artist,'')) = ?1 ORDER BY id"
    )))
    .bind(artist_lower)
    .fetch_all(pool)
    .await
}

/// Songs of one album ordered by track number (unknown track numbers last).
pub async fn find_songs_by_album_by_track(
    pool: &SqlitePool,
    album_id: i64,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE album_id = ?1 ORDER BY CASE WHEN track_number = 0 THEN 1 ELSE 0 END, track_number, id"
    )))
    .bind(album_id)
    .fetch_all(pool)
    .await
}

/// Songs by any artist other than the given lowercase name.
pub async fn find_songs_by_other_artists(
    pool: &SqlitePool,
    artist_lower: &str,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE LOWER(COALESCE(artist,'')) <> ?1 ORDER BY id"
    )))
    .bind(artist_lower)
    .fetch_all(pool)
    .await
}

pub async fn find_songs_other_albums_by_artist(
    pool: &SqlitePool,
    artist_lower: &str,
    album_lower: &str,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE LOWER(COALESCE(artist,'')) = ?1 AND LOWER(COALESCE(album,'')) <> ?2 ORDER BY id"
    )))
    .bind(artist_lower)
    .bind(album_lower)
    .fetch_all(pool)
    .await
}

/// `SongLinks.findAlbumId` (name + optional album artist).
pub async fn find_album_id_for_name(
    pool: &SqlitePool,
    name: &str,
    artist: Option<&str>,
) -> Result<Option<i64>, sqlx::Error> {
    if name.trim().is_empty() {
        return Ok(None);
    }
    let name_key = normalize_link_key(Some(name));
    let artist_key = normalize_link_key(Some(artist.unwrap_or("")));
    sqlx::query_scalar("SELECT id FROM album WHERE name_key = ?1 AND artist_key = ?2 LIMIT 1")
        .bind(&name_key)
        .bind(&artist_key)
        .fetch_optional(pool)
        .await
}

pub async fn find_artist_id_by_name(
    pool: &SqlitePool,
    name: &str,
) -> Result<Option<i64>, sqlx::Error> {
    if name.trim().is_empty() {
        return Ok(None);
    }
    let name_key = normalize_link_key(Some(name));
    sqlx::query_scalar("SELECT id FROM artist WHERE name_key = ?1 LIMIT 1")
        .bind(&name_key)
        .fetch_optional(pool)
        .await
}

/// Distinct canonical genre names (`SongService.getDistinctGenres`).
pub async fn distinct_genre_names(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT DISTINCT genre_name FROM song_genres ORDER BY genre_name")
        .fetch_all(pool)
        .await
}

/// Find a track by (lowercase) artist + title used by smart-shuffle selection.
pub async fn find_songs_by_genre_key_all(
    pool: &SqlitePool,
    genre_key: &str,
) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as::<_, SongRow>(sqlx::AssertSqlSafe(format!(
        "{SONG_SELECT} WHERE id IN (SELECT song_id FROM song_genres WHERE genre_key = ?1) ORDER BY id"
    )))
    .bind(genre_key)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ArtistRow {
    pub id: i64,
    pub name: String,
}

pub async fn find_artist(pool: &SqlitePool, id: i64) -> Result<Option<ArtistRow>, sqlx::Error> {
    sqlx::query_as::<_, ArtistRow>("SELECT id, name FROM artist WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await
}
