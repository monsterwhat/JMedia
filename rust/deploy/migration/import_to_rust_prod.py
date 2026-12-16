#!/usr/bin/env python3
"""Import the exported production JMedia H2 data into the Rust test SQLite DBs.

The Rust test home already has schema migrations applied; this script clears the
application tables (keeping _sqlx_migrations/app_meta/sqlite_sequence) and loads
the exported JSONL rows with paths rewritten to the isolated test home.
"""
import base64
import json
import os
import sqlite3
import sys
import time
from collections import defaultdict

HOME = "/home/alvaro/.jmedia"
EXPORT = "/home/alvaro/jmedia-cutover/export"
PROD_HOME_PREFIX = "/home/alvaro/.jmedia/"
TEST_HOME_PREFIX = HOME + "/"
SETTINGS_DB = os.path.join(HOME, "jmedia-settings.db")
VIDEO_DB = os.path.join(HOME, "jmedia-video.db")
MUSIC_DB = os.path.join(HOME, "jmedia-music.db")
OLD_ADMIN_HASH = None


def log(msg):
    print(f"[{time.strftime('%H:%M:%S')}] {msg}", flush=True)


def rewrite_path(v):
    if isinstance(v, str) and v.startswith(PROD_HOME_PREFIX):
        return TEST_HOME_PREFIX + v[len(PROD_HOME_PREFIX):]
    return v


def rewrite_local(v):
    """Rewrite only absolute .jmedia paths; leave /mnt/media sidecars and remote URLs alone."""
    return rewrite_path(v)


def B(v):
    if v is None:
        return None
    return 1 if bool(v) else 0


def arr(items):
    return json.dumps(items, ensure_ascii=False)


def rows(path):
    with open(path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                yield json.loads(line)


def read_jsonl(path):
    p = os.path.join(EXPORT, path)
    if not os.path.exists(p):
        return []
    return list(rows(p))


def fill_child(collections, key_id, value_key, row):
    v = row.get(value_key)
    if v is not None:
        collections[row[key_id]].append(v)


def build_collections(sub, spec):
    """spec: {file_name: (id_key, value_key)} -> {table: defaultdict(list)}"""
    out = {}
    for fname, (ider, val) in spec.items():
        d = defaultdict(list)
        p = os.path.join(EXPORT, sub, fname + ".jsonl")
        if os.path.exists(p):
            for r in rows(p):
                fill_child(d, ider, val, r)
        out[fname] = d
    return out


def decode_blob(v):
    if v is None:
        return None
    if isinstance(v, dict):
        if "__b64__" in v:
            return sqlite3.Binary(base64.b64decode(v["__b64__"]))
        raise ValueError(f"unknown blob object {v!r}")
    if isinstance(v, str):
        return sqlite3.Binary(base64.b64decode(v))
    raise ValueError(f"unknown blob value {type(v)}")


def table_columns(con, table):
    return [(r[1], bool(r[3]), r[4], bool(r[5])) for r in con.execute(f'PRAGMA table_info("{table}")')]


def insert_rows(con, table, mapping_rows, conflict=""):
    cols_info = table_columns(con, table)
    cols = [c[0] for c in cols_info]
    info = {c[0]: c for c in cols_info}
    if not mapping_rows:
        return 0
    # Determine keys from first dict; every row must have the same keys.
    first = mapping_rows[0]
    keys = list(first.keys())
    for k in keys:
        if k not in info:
            raise RuntimeError(f"{table}: unknown column {k}")
    for r in mapping_rows:
        for k in keys:
            if k not in r:
                raise RuntimeError(f"{table}: row missing key {k}")
    # Ensure required non-null columns without defaults are covered.
    for name, notnull, dflt, pk in cols_info:
        if notnull and dflt is None and not pk and name not in info:
            pass
        if notnull and dflt is None and not pk and name not in keys:
            raise RuntimeError(f"{table}: required NOT NULL column {name} not supplied")
    sql = f'INSERT {conflict} INTO "{table}" ({", ".join(chr(34)+k+chr(34) for k in keys)}) VALUES ({", ".join("?" for _ in keys)})'
    vals = [tuple(r[k] for k in keys) for r in mapping_rows]
    con.executemany(sql, vals)
    return len(vals)


def clear_db(path, label):
    con = sqlite3.connect(path, timeout=30)
    con.execute("PRAGMA foreign_keys=OFF")
    con.execute("PRAGMA synchronous=OFF")
    con.execute("PRAGMA journal_mode=MEMORY")
    tables = [r[0] for r in con.execute(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name != '_sqlx_migrations' ORDER BY name"
    )]
    for t in tables:
        if t == "app_meta":
            con.execute("DELETE FROM app_meta WHERE key != 'schema_origin'")
        else:
            con.execute(f'DELETE FROM "{t}"')
    if con.execute("SELECT name FROM sqlite_master WHERE type='table' AND name='sqlite_sequence'").fetchone():
        con.execute("DELETE FROM sqlite_sequence")
    con.commit()
    log(f"cleared {label} ({len(tables)} tables)")
    return con


def finish_db(con, path, label, vacuum_before=False):
    con.commit()
    # Verify foreign keys before closing (FK enforcement is off on this connection).
    bad = con.execute("PRAGMA foreign_key_check").fetchall()
    if bad:
        log(f"WARNING {label}: foreign_key_check returned {len(bad)} rows; sample={bad[:10]}")
    else:
        log(f"{label}: foreign_key_check OK")
    seq = con.execute("SELECT name, seq FROM sqlite_sequence ORDER BY name").fetchall() if con.execute("SELECT name FROM sqlite_master WHERE name='sqlite_sequence'").fetchone() else []
    con.close()
    con = sqlite3.connect(path, timeout=30)
    con.execute("PRAGMA journal_mode=DELETE")
    con.execute("PRAGMA synchronous=NORMAL")
    log(f"{label}: vacuuming (size before={os.path.getsize(path)/1e6:.1f} MB)")
    con.execute("VACUUM")
    con.commit()
    con.close()
    log(f"{label}: vacuum done (size after={os.path.getsize(path)/1e6:.1f} MB), sequences={seq[:8]}")


def map_settings(h):
    # Java enum ordinals -> Rust string names (H2 stores Hibernate ordinal values)
    download = ["NONE", "YOUTUBE", "SPOTDL"]
    strategy = ["IMMEDIATELY", "AFTER_FAILURES", "ONLY_ON_RATE_LIMIT", "SMART_ADAPTIVE"]
    channel = ["STABLE", "NIGHTLY", "MASTER"]

    def enum_val(v, table, default):
        if v is None:
            return default
        if isinstance(v, int):
            return table[v] if 0 <= v < len(table) else default
        return str(v)

    direct = [
        ("library_path", "librarypath"),
        ("video_library_path", "videolibrarypath"),
        ("first_time_setup", "firsttimesetup"),
        ("active_profile_ids_json", "activeprofileidsjson"),
        ("run_as_service", "runasservice"),
        ("output_format", "outputformat"),
        ("download_threads", "downloadthreads"),
        ("search_threads", "searchthreads"),
        ("current_version", "currentversion"),
        ("last_update_check", "lastupdatecheck"),
        ("auto_update_enabled", "autoupdateenabled"),
        ("thumbnail_api_delay_ms", "thumbnailapidelayms"),
        ("thumbnail_max_retries", "thumbnailmaxretries"),
        ("thumbnail_processing_threads", "thumbnailprocessingthreads"),
        ("thumbnail_prefer_api", "thumbnailpreferapi"),
        ("thumbnail_regenerate_on_reload", "thumbnailregenerateonreload"),
        ("tmdb_api_key", "tmdbapikey"),
        ("omdb_api_key", "omdbapikey"),
        ("cookies_file_path", "cookiesfilepath"),
        ("xtream_allow_private_stream_sources", "xtreamallowprivatestreamsources"),
        ("youtube_enabled", "youtubeenabled"),
        ("spotdl_enabled", "spotdlenabled"),
        ("max_retry_attempts", "maxretryattempts"),
        ("retry_wait_time_ms", "retrywaittimems"),
        ("switch_threshold", "switchthreshold"),
        ("enable_smart_rate_limit_handling", "enablesmartratelimithandling"),
        ("fallback_on_long_wait", "fallbackonlongwait"),
        ("max_acceptable_wait_time_ms", "maxacceptablewaittimems"),
        ("bpm_tolerance", "bpmtolerance"),
        ("bpm_tolerance_overrides", "bpmtoleranceoverrides"),
        ("dj_mode_enabled", "djmodeenabled"),
        ("dj_mode_sections", "djmodesections"),
        ("dj_mode_trigger_percent", "djmodetriggerpercent"),
        ("dj_mode_bpm_tolerance", "djmodebpmtolerance"),
        ("dj_mode_crossfade_seconds", "djmodecrossfadeseconds"),
        ("enable_metadata_enrichment", "enablemetadataenrichment"),
        ("enable_bpm_extraction", "enablebpmextraction"),
        ("tmdb_enabled", "tmdbenabled"),
        ("omdb_enabled", "omdbenabled"),
        ("imdb_dev_enabled", "imdbdevenabled"),
        ("tvmaze_enabled", "tvmazeenabled"),
        ("intro_db_enabled", "introdbenabled"),
        ("music_brainz_enabled", "musicbrainzenabled"),
        ("acoustic_brainz_enabled", "acousticbrainzenabled"),
        ("deezer_enabled", "deezerenabled"),
        ("the_audio_db_enabled", "theaudiodbenabled"),
        ("auto_skip_intro", "autoskipintro"),
        ("auto_skip_recap", "autoskiprecap"),
        ("auto_skip_outro", "autoskipoutro"),
        ("sync_enabled", "syncenabled"),
        ("sync_schedule", "syncschedule"),
        ("sync_api_key", "syncapikey"),
        ("sync_music_enabled", "syncmusicenabled"),
        ("sync_video_enabled", "syncvideoenabled"),
        ("sync_timelines_enabled", "synctimelinesenabled"),
        ("sync_playlists_enabled", "syncplaylistsenabled"),
        ("sync_subtitles_enabled", "syncsubtitlesenabled"),
        ("sync_item_limit", "syncitemlimit"),
        ("default_player", "defaultplayer"),
        ("max_concurrent_transcodes", "maxconcurrenttranscodes"),
        ("max_complete_cache_files", "maxcompletecachefiles"),
        ("hardware_acceleration_enabled", "hardwareaccelerationenabled"),
        ("audio_analysis_threads", "audioanalysisthreads"),
        ("analysis_worker_batch_size", "analysisworkerbatchsize"),
        ("dj_enrichment_analysis_threads", "djenrichmentanalysisthreads"),
        ("dj_enrichment_metadata_threads", "djenrichmentmetadatathreads"),
        ("music_scan_threads", "musicscanthreads"),
        ("video_scan_threads", "videoscanthreads"),
        ("stream_check_threads", "streamcheckthreads"),
        ("video_enrichment_threads", "videoenrichmentthreads"),
        ("youtube_force_ipv4", "youtubeforceipv4"),
        ("youtube_force_ipv6", "youtubeforceipv6"),
        ("youtube_user_agent", "youtubeuseragent"),
        ("youtube_extractor_args", "youtubeextractorargs"),
        ("youtube_impersonate", "youtubeimpersonate"),
        ("youtube_player_client", "youtubeplayerclient"),
    ]
    bools = {
        "first_time_setup", "run_as_service", "auto_update_enabled", "thumbnail_prefer_api",
        "thumbnail_regenerate_on_reload", "xtream_allow_private_stream_sources",
        "youtube_enabled", "spotdl_enabled", "enable_smart_rate_limit_handling",
        "fallback_on_long_wait", "dj_mode_enabled", "enable_metadata_enrichment",
        "enable_bpm_extraction", "tmdb_enabled", "omdb_enabled", "imdb_dev_enabled",
        "tvmaze_enabled", "intro_db_enabled", "music_brainz_enabled",
        "acoustic_brainz_enabled", "deezer_enabled", "the_audio_db_enabled",
        "auto_skip_intro", "auto_skip_recap", "auto_skip_outro", "sync_enabled",
        "sync_music_enabled", "sync_video_enabled", "sync_timelines_enabled",
        "sync_playlists_enabled", "sync_subtitles_enabled", "hardware_acceleration_enabled",
        "youtube_force_ipv4", "youtube_force_ipv6",
    }
    row = {"id": 1}
    for target, src in direct:
        v = h.get(src)
        if target in bools:
            v = B(v)
        row[target] = v
    row["primary_source"] = enum_val(h.get("primarysource"), download, "YOUTUBE")
    row["secondary_source"] = enum_val(h.get("secondarysource"), download, "NONE")
    row["switch_strategy"] = enum_val(h.get("switchstrategy"), strategy, "AFTER_FAILURES")
    row["youtube_update_channel"] = enum_val(h.get("youtubeupdatechannel"), channel, "STABLE")

    return row


def import_settings():
    con = clear_db(SETTINGS_DB, "settings")
    users = []
    for h in read_jsonl("settings/APP_USER.jsonl"):
        users.append({
            "id": h["id"], "username": h["username"], "password_hash": h["passwordhash"],
            "group_name": h["groupname"], "last_login_at": h["lastloginat"],
            "announced_at": h["announcedat"], "must_change_password": B(h["mustchangepassword"]),
        })
    insert_rows(con, "app_user", users)

    profiles = []
    for h in read_jsonl("settings/PROFILE.jsonl"):
        profiles.append({
            "id": h["id"], "name": h["name"], "is_main_profile": B(h["ismainprofile"]),
            "sidebar_position": h["sidebarposition"] or "left", "hls_streaming": B(h["hlsstreaming"]),
            "user_id": h["userid"], "hidden_playlist_ids_json": h["hiddenplaylistidsjson"],
        })
    insert_rows(con, "profile", profiles)

    sessions = []
    for h in read_jsonl("settings/SESSION.jsonl"):
        sessions.append({
            "id": h["id"], "session_id": h["sessionid"], "user_id": h["userid"],
            "username": h["username"], "ip_address": h["ipaddress"], "user_agent": h["useragent"],
            "created_at": h["createdat"], "last_activity": h["lastactivity"], "active": B(h["active"]),
        })
    insert_rows(con, "session", sessions)

    settings = [map_settings(h) for h in read_jsonl("settings/SETTINGS.jsonl")]
    insert_rows(con, "settings", settings)
    finish_db(con, SETTINGS_DB, "settings")
    log(f"settings imported: {len(users)} users, {len(profiles)} profiles, {len(sessions)} sessions")


def import_video():
    con = clear_db(VIDEO_DB, "video")
    t0 = time.time()

    # Collection child tables -> JSON list columns.
    vid_cols = build_collections("video", {
        "VIDEO_GENRES_LIST": ("video_id", "genre"),
        "VIDEO_DIRECTORS": ("video_id", "director"),
        "VIDEO_WRITERS": ("video_id", "writer"),
        "VIDEO_CAST": ("video_id", "cast_member"),
        "VIDEO_PRODUCTION_COMPANIES": ("video_id", "company"),
        "VIDEO_NETWORKS": ("video_id", "network"),
        "VIDEO_AKAS": ("video_id", "aka"),
        "VIDEO_KEYWORDS": ("video_id", "keyword"),
    })
    ser_cols = build_collections("video", {
        "SERIES_GENRES": ("series_id", "genre"),
        "SERIES_DIRECTORS": ("series_id", "director"),
        "SERIES_WRITERS": ("series_id", "writer"),
        "SERIES_CAST": ("series_id", "cast_member"),
        "SERIES_PRODUCTION_COMPANIES": ("series_id", "company"),
        "SERIES_NETWORKS": ("series_id", "network"),
        "SERIES_AKAS": ("series_id", "aka"),
        "SERIES_KEYWORDS": ("series_id", "keyword"),
    })
    log(f"video: loaded collection maps in {time.time()-t0:.1f}s")

    series = []
    for h in read_jsonl("video/SERIES.jsonl"):
        sid = h["id"]
        row = {
            "id": sid,
            "logo_path": rewrite_local(h.get("logopath")),
            "poster_path": rewrite_local(h.get("posterpath")),
            "backdrop_path": rewrite_local(h.get("backdroppath")),
            "hero_path": rewrite_local(h.get("heropath")),
            "fanart_path": rewrite_local(h.get("fanartpath")),
            "still_path": rewrite_local(h.get("stillpath")),
            "title": h.get("title") or "",
            "description": h.get("description"),
            "tagline": h.get("tagline"),
            "overview": h.get("overview"),
            "genres_json": arr(ser_cols["SERIES_GENRES"].get(sid, [])),
            "directors_json": arr(ser_cols["SERIES_DIRECTORS"].get(sid, [])),
            "writers_json": arr(ser_cols["SERIES_WRITERS"].get(sid, [])),
            "cast_json": arr(ser_cols["SERIES_CAST"].get(sid, [])),
            "production_companies_json": arr(ser_cols["SERIES_PRODUCTION_COMPANIES"].get(sid, [])),
            "networks_json": arr(ser_cols["SERIES_NETWORKS"].get(sid, [])),
            "imdb_rating": h.get("imdbrating"),
            "tmdb_rating": h.get("tmdbrating"),
            "metacritic_rating": h.get("metacriticrating"),
            "vote_count": h.get("votecount"),
            "popularity_score": h.get("popularityscore"),
            "release_year": h.get("releaseyear"),
            "runtime_mins": h.get("runtimemins"),
            "mpaa_rating": h.get("mpaarating"),
            "status": h.get("status"),
            "original_language": h.get("originallanguage"),
            "production_countries": h.get("productioncountries"),
            "release_date": h.get("releasedate"),
            "trailer_url": h.get("trailerurl"),
            "parents_guide": h.get("parentsguide"),
            "season_episode_counts": h.get("seasonepisodecounts"),
            "absolute_season_lengths": h.get("absoluteseasonlengths"),
            "force_absolute_numbering": B(h.get("forceabsolutenumbering")) if h.get("forceabsolutenumbering") is not None else None,
            "imdb_id": h.get("imdbid"),
            "tmdb_id": h.get("tmdbid"),
            "tvdb_id": h.get("tvdbid"),
            "budget": h.get("budget"),
            "revenue": h.get("revenue"),
            "collection_name": h.get("collectionname"),
            "franchise_name": h.get("franchisename"),
            "akas_json": arr(ser_cols["SERIES_AKAS"].get(sid, [])),
            "keywords_json": arr(ser_cols["SERIES_KEYWORDS"].get(sid, [])),
        }
        series.append(row)
    insert_rows(con, "series", series)
    log(f"series: {len(series)}")

    videos = []
    for h in read_jsonl("video/VIDEO.jsonl"):
        vid = h["id"]
        row = {
            "id": vid,
            "path": h.get("path"),
            "filename": h.get("filename"),
            "type": h.get("type"),
            "series_id": h.get("series_id"),
            "content_type": h.get("contenttype"),
            "season_suffix": h.get("seasonsuffix"),
            "title": h.get("title"),
            "series_title": h.get("seriestitle"),
            "episode_title": h.get("episodetitle"),
            "season_number": h.get("seasonnumber"),
            "season_name": h.get("seasonname"),
            "episode_number": h.get("episodenumber"),
            "folder": h.get("folder"),
            "release_year": h.get("releaseyear"),
            "description": h.get("description"),
            "tagline": h.get("tagline"),
            "overview": h.get("overview"),
            "imdb_rating": h.get("imdbrating") if h.get("imdbrating") is not None else 0.0,
            "tmdb_rating": h.get("tmdbrating") if h.get("tmdbrating") is not None else 0.0,
            "metacritic_rating": h.get("metacriticrating"),
            "awards": h.get("awards"),
            "user_rating": h.get("userrating") if h.get("userrating") is not None else 0.0,
            "mpaa_rating": h.get("mpaarating"),
            "vote_count": h.get("votecount") if h.get("votecount") is not None else 0,
            "popularity_score": h.get("popularityscore") if h.get("popularityscore") is not None else 0.0,
            "genres_json": arr(vid_cols["VIDEO_GENRES_LIST"].get(vid, [])),
            "directors_json": arr(vid_cols["VIDEO_DIRECTORS"].get(vid, [])),
            "writers_json": arr(vid_cols["VIDEO_WRITERS"].get(vid, [])),
            "cast_json": arr(vid_cols["VIDEO_CAST"].get(vid, [])),
            "production_companies_json": arr(vid_cols["VIDEO_PRODUCTION_COMPANIES"].get(vid, [])),
            "networks_json": arr(vid_cols["VIDEO_NETWORKS"].get(vid, [])),
            "runtime_mins": h.get("runtimemins"),
            "budget": h.get("budget"),
            "revenue": h.get("revenue"),
            "status": h.get("status"),
            "original_language": h.get("originallanguage"),
            "production_countries": h.get("productioncountries"),
            "release_date": h.get("releasedate"),
            "trailer_url": h.get("trailerurl"),
            "parents_guide": h.get("parentsguide"),
            "akas_json": arr(vid_cols["VIDEO_AKAS"].get(vid, [])),
            "keywords_json": arr(vid_cols["VIDEO_KEYWORDS"].get(vid, [])),
            "imdb_id": h.get("imdbid"),
            "tmdb_id": h.get("tmdbid"),
            "tvdb_id": h.get("tvdbid"),
            "collection_name": h.get("collectionname"),
            "franchise_name": h.get("franchisename"),
            "collection_order": h.get("collectionorder"),
            "resolution": h.get("resolution"),
            "display_resolution": h.get("displayresolution"),
            "video_codec": h.get("videocodec"),
            "video_profile": h.get("videoprofile"),
            "bitrate": h.get("bitrate") if h.get("bitrate") is not None else 0,
            "frame_rate": h.get("framerate") if h.get("framerate") is not None else 0,
            "aspect_ratio": h.get("aspectratio") if h.get("aspectratio") is not None else 0.0,
            "release_group": h.get("releasegroup"),
            "source": h.get("source"),
            "confidence_score": h.get("confidencescore") if h.get("confidencescore") is not None else 0.0,
            "audio_codec": h.get("audiocodec"),
            "audio_profile": h.get("audioprofile"),
            "audio_channels": h.get("audiochannels") if h.get("audiochannels") is not None else 0,
            "primary_audio_language": h.get("primaryaudiolanguage"),
            "audio_bitrate": h.get("audiobitrate") if h.get("audiobitrate") is not None else 0,
            "container": h.get("container"),
            "format": h.get("format"),
            "duration": h.get("duration") if h.get("duration") is not None else 0,
            "size": h.get("size") if h.get("size") is not None else 0,
            "file_size": h.get("filesize") if h.get("filesize") is not None else 0,
            "media_hash": h.get("mediahash"),
            "quality": h.get("quality"),
            "last_modified": h.get("lastmodified") if h.get("lastmodified") is not None else 0,
            "thumbnail_path": rewrite_local(h.get("thumbnailpath")),
            "poster_path": rewrite_local(h.get("posterpath")),
            "backdrop_path": rewrite_local(h.get("backdroppath")),
            "fanart_path": rewrite_local(h.get("fanartpath")),
            "logo_path": rewrite_local(h.get("logopath")),
            "hero_path": rewrite_local(h.get("heropath")),
            "still_path": rewrite_local(h.get("stillpath")),
            "default_subtitle_track_id": h.get("defaultsubtitletrackid"),
            "preferred_subtitle_language": h.get("preferredsubtitlelanguage"),
            "has_subtitles": B(h.get("hassubtitles")),
            "auto_select_subtitles": B(h.get("autoselectsubtitles")),
            "default_audio_track_id": h.get("defaultaudiotrackid"),
            "preferred_audio_language": h.get("preferredaudiolanguage"),
            "has_multiple_audio_track": B(h.get("hasmultipleaudiotrack")),
            "date_added": h.get("dateadded"),
            "last_watched": h.get("lastwatched"),
            "date_modified": h.get("datemodified"),
            "favorite": B(h.get("favorite")),
            "favorited_at": h.get("favoritedat"),
            "user_rating_stars": h.get("userratingstars") if h.get("userratingstars") is not None else 0,
            "user_rating_date": h.get("userratingdate"),
            "user_notes": h.get("usernotes"),
            "play_count": h.get("playcount") if h.get("playcount") is not None else 0,
            "average_playback_speed": h.get("averageplaybackspeed") if h.get("averageplaybackspeed") is not None else 1.0,
            "skip_intro_enabled": B(h.get("skipintroenabled")),
            "autoplay_next": B(h.get("autoplaynext")),
            "intro_start": h.get("introstart"),
            "intro_end": h.get("introend"),
            "outro_start": h.get("outrostart"),
            "outro_end": h.get("outroend"),
            "recap_start": h.get("recapstart"),
            "recap_end": h.get("recapend"),
            "show_imdb_id": h.get("showimdbid"),
            "is_active": B(h.get("isactive")) if h.get("isactive") is not None else 1,
            "series_title_manually_edited": B(h.get("seriestitlemanuallyedited")),
            "title_manually_edited": B(h.get("titlemanuallyedited")),
            "season_manually_edited": B(h.get("seasonmanuallyedited")),
            "episode_manually_edited": B(h.get("episodemanuallyedited")),
            "metadata_ignored": B(h.get("metadataignored")) if h.get("metadataignored") is not None else None,
            "enrichment_status": h.get("enrichmentstatus"),
        }
        videos.append(row)
    # Batch insert video rows (large column count; executemany is fine)
    insert_rows(con, "video", videos)
    log(f"video: {len(videos)} ({time.time()-t0:.1f}s)")

    media_files = []
    for h in read_jsonl("video/MEDIAFILE.jsonl"):
        media_files.append({
            "id": h["id"], "path": h.get("path"), "size": h.get("size") if h.get("size") is not None else 0,
            "last_modified": h.get("lastmodified") if h.get("lastmodified") is not None else 0,
            "media_hash": h.get("mediahash"), "type": h.get("type"),
            "duration_seconds": h.get("durationseconds") if h.get("durationseconds") is not None else 0,
            "width": h.get("width") if h.get("width") is not None else 0,
            "height": h.get("height") if h.get("height") is not None else 0,
            "video_codec": h.get("videocodec"), "audio_codec": h.get("audiocodec"),
            "container_format": h.get("containerformat"),
            "bitrate": h.get("bitrate") if h.get("bitrate") is not None else 0,
            "frame_rate": h.get("framerate") if h.get("framerate") is not None else 0.0,
            "pixel_format": h.get("pixelformat"),
            "audio_channels": h.get("audiochannels") if h.get("audiochannels") is not None else 0,
            "audio_language": h.get("audiolanguage"), "subtitle_languages": h.get("subtitlelanguages"),
            "aspect_ratio": h.get("aspectratio"),
            "has_multiple_audio_tracks": B(h.get("hasmultipleaudiotracks")),
            "has_embedded_subtitles": B(h.get("hasembeddedsubtitles")),
            "release_group": h.get("releasegroup"), "source": h.get("source"),
        })
    insert_rows(con, "media_file", media_files)
    log(f"media_file: {len(media_files)}")

    audio = []
    for h in read_jsonl("video/AUDIOTRACK.jsonl"):
        audio.append({
            "id": h["id"], "video_id": h.get("video_id"), "filename": h.get("filename"),
            "full_path": h.get("fullpath"), "format": h.get("format"),
            "language_code": h.get("languagecode"), "language_name": h.get("languagename"),
            "display_name": h.get("displayname"), "is_default": B(h.get("isdefault")),
            "is_embedded": B(h.get("isembedded")), "track_index": h.get("trackindex"),
            "codec": h.get("codec"), "channels": h.get("channels"), "bitrate": h.get("bitrate"),
            "sample_rate": h.get("samplerate"), "title": h.get("title"),
            "is_active": B(h.get("isactive")) if h.get("isactive") is not None else 1,
        })
    insert_rows(con, "audio_track", audio)
    log(f"audio_track: {len(audio)}")

    subs = []
    for h in read_jsonl("video/SUBTITLETRACK.jsonl"):
        subs.append({
            "id": h["id"], "video_id": h.get("video_id"), "filename": h.get("filename"),
            "full_path": h.get("fullpath"), "format": h.get("format"), "encoding": h.get("encoding"),
            "file_size": h.get("filesize"), "language_code": h.get("languagecode"),
            "language_name": h.get("languagename"), "display_name": h.get("displayname"),
            "is_forced": B(h.get("isforced")), "is_sdh": B(h.get("issdh")),
            "is_default": B(h.get("isdefault")), "is_embedded": B(h.get("isembedded")),
            "is_manual": B(h.get("is_manual")) if h.get("is_manual") is not None else 0,
            "styling_data": h.get("stylingdata"), "track_index": h.get("trackindex"),
            "codec": h.get("codec"), "user_preference_order": h.get("userpreferenceorder"),
            "is_ai_generated": B(h.get("isaigenerated")),
            "is_active": B(h.get("isactive")) if h.get("isactive") is not None else 1,
        })
    insert_rows(con, "subtitle_track", subs)
    log(f"subtitle_track: {len(subs)}")

    genres = []
    for h in read_jsonl("video/GENRE.jsonl"):
        genres.append({
            "id": h["id"], "name": h.get("name"), "slug": h.get("slug"),
            "description": h.get("description"), "color": h.get("color"), "icon": h.get("icon"),
            "sort_order": h.get("sortorder"), "is_active": B(h.get("isactive")) if h.get("isactive") is not None else 1,
            "parent_genre_id": h.get("parent_genre_id"),
        })
    insert_rows(con, "genre", genres)
    log(f"genre: {len(genres)}")

    vgenres = []
    for h in read_jsonl("video/VIDEO_GENRES.jsonl"):
        vgenres.append({
            "id": h["id"], "video_id": h.get("video_id"), "genre_id": h.get("genre_id"),
            "relevance": h.get("relevance") if h.get("relevance") is not None else 1.0,
            "order_index": h.get("orderindex") if h.get("orderindex") is not None else 0,
        })
    insert_rows(con, "video_genres", vgenres)
    log(f"video_genres: {len(vgenres)}")

    progress = []
    for h in read_jsonl("video/VIDEO_PROGRESS.jsonl"):
        progress.append({
            "id": h["id"], "profile_id": h["profile_id"], "video_id": h["video_id"],
            "current_time": h.get("currenttime") if h.get("currenttime") is not None else 0.0,
            "watch_progress": h.get("watchprogress") if h.get("watchprogress") is not None else 0.0,
            "watched": B(h.get("watched")) if h.get("watched") is not None else 0,
            "last_updated": h.get("lastupdated"),
            "favorite": B(h.get("favorite")) if h.get("favorite") is not None else 0,
            "favorited_at": h.get("favoritedat"),
        })
    insert_rows(con, "video_progress", progress)
    log(f"video_progress: {len(progress)}")

    vhistory = []
    for h in read_jsonl("video/VIDEOHISTORY.jsonl"):
        vhistory.append({
            "id": h["id"], "media_file_id": h.get("mediafile_id"), "profile_id": h.get("profile_id"),
            "played_at": h.get("playedat"),
        })
    insert_rows(con, "video_history", vhistory)
    log(f"video_history: {len(vhistory)}")

    pss = []
    for h in read_jsonl("video/PROFILESESSIONSTATE.jsonl"):
        cue = h.get("cue") or "[]"
        try:
            json.loads(cue)
        except Exception as e:
            log(f"WARN profile_session_state id={h['id']} bad cue json ({e}); using []")
            cue = "[]"
        pss.append({
            "id": h["id"], "profile_id": h.get("profile_id"),
            "current_video_id": h.get("currentvideoid"), "playing": B(h.get("playing")),
            "volume": h.get("volume") if h.get("volume") is not None else 1.0,
            "cue_json": cue, "cue_index": h.get("cueindex") if h.get("cueindex") is not None else 0,
            "current_time": h.get("currenttime") if h.get("currenttime") is not None else 0.0,
            "last_videos_json": "[]", "original_cue_json": "[]",
            "repeat_mode": h.get("repeatmode") or "OFF", "collection_id": h.get("collectionid"),
            "preferred_audio_language": h.get("preferredaudiolanguage"),
            "default_audio_track_id": h.get("defaultaudiotrackid"),
            "desktop_player_open": B(h.get("desktopplayeropen")),
            "last_update_time": h.get("lastupdatetime") if h.get("lastupdatetime") is not None else 0,
        })
    insert_rows(con, "profile_session_state", pss)
    log(f"profile_session_state: {len(pss)}")

    collections = []
    for h in read_jsonl("video/MEDIA_COLLECTION.jsonl"):
        collections.append({
            "id": h["id"], "profile_id": h.get("profile_id"), "is_public": B(h.get("ispublic")),
            "name": h.get("name"), "description": h.get("description"),
            "sort_order": h.get("sortorder") if h.get("sortorder") is not None else 0,
            "created_date": h.get("createddate"), "cover_video_id": h.get("covervideoid"),
        })
    insert_rows(con, "media_collection", collections)
    log(f"media_collection: {len(collections)}")

    entries = []
    for h in read_jsonl("video/COLLECTION_ENTRY.jsonl"):
        entries.append({
            "id": h["id"], "collection_id": h.get("collection_id"), "video_id": h.get("video_id"),
            "external_video_id": h.get("external_video_id"), "series_id": h.get("series_id"),
            "order_index": h.get("orderindex") if h.get("orderindex") is not None else 0,
            "notes": h.get("notes"),
        })
    insert_rows(con, "collection_entry", entries)
    log(f"collection_entry: {len(entries)}")

    requests = []
    for h in read_jsonl("video/MEDIA_REQUEST.jsonl"):
        requests.append({
            "id": h["id"], "token": h.get("token"), "kind": h.get("kind"), "title": h.get("title"),
            "release_year": h.get("release_year"), "poster_url": h.get("posterurl"),
            "media_type": h.get("mediatype"), "tmdb_id": h.get("tmdbid"),
            "requested_by": h.get("requestedby"), "created_at": h.get("createdat"),
            "status": h.get("status"),
        })
    insert_rows(con, "media_request", requests)
    log(f"media_request: {len(requests)}")

    m3u = []
    for h in read_jsonl("video/M3U_PLAYLIST.jsonl"):
        m3u.append({
            "id": h["id"], "profile_id": h.get("profile_id"), "url": h.get("url"), "name": h.get("name"),
            "type": h.get("type"), "channel_count": h.get("channelcount") if h.get("channelcount") is not None else 0,
            "last_refreshed": h.get("lastrefreshed"),
            "is_active": B(h.get("isactive")) if h.get("isactive") is not None else 1,
            "created_at": h.get("createdat"),
        })
    insert_rows(con, "m3u_playlist", m3u)
    log(f"m3u_playlist: {len(m3u)}")

    channels = []
    for h in read_jsonl("video/LIVE_CHANNEL.jsonl"):
        channels.append({
            "id": h["id"], "profile_id": h.get("profile_id"), "playlist_id": h.get("playlist_id"),
            "name": h.get("name"), "stream_url": h.get("streamurl"), "logo_url": h.get("logourl"),
            "group_title": h.get("grouptitle"), "group_titles": h.get("grouptitles"),
            "catchup_type": h.get("catchuptype"), "catchup_source": h.get("catchupsource"),
            "catchup_days": h.get("catchupdays"), "catchup_correction_hours": h.get("catchupcorrectionhours"),
            "tvg_id": h.get("tvgid"), "tvg_name": h.get("tvgname"), "country": h.get("country"),
            "channel_number": h.get("channelnumber"),
            "is_favorite": B(h.get("isfavorite")) if h.get("isfavorite") is not None else 0,
            "is_radio": B(h.get("isradio")) if h.get("isradio") is not None else 0,
            "stream_status": h.get("streamstatus"), "last_checked": h.get("lastchecked"),
            "last_watched": h.get("lastwatched"), "created_at": h.get("createdat"),
        })
    insert_rows(con, "live_channel", channels)
    log(f"live_channel: {len(channels)}")

    groups = []
    for h in read_jsonl("video/LIVE_GROUP_CATEGORY.jsonl"):
        groups.append({
            "id": h["id"], "group_key": h["group_key"], "category_id": h["category_id"],
            "created_at": h.get("created_at"),
        })
    insert_rows(con, "live_group_category", groups)
    log(f"live_group_category: {len(groups)}")

    xtream = []
    for h in read_jsonl("settings/XTREAM_SESSION.jsonl"):
        xtream.append({
            "id": h["id"], "session_id": h.get("sessionid"), "user_id": h.get("userid"),
            "username": h.get("username"), "type": h.get("type"), "stream_id": h.get("streamid"),
            "ext": h.get("ext"), "ip_address": h.get("ipaddress"), "user_agent": h.get("useragent"),
            "title": h.get("title"), "started_at": h.get("startedat"), "ended_at": h.get("endedat"),
            "duration_seconds": h.get("durationseconds") if h.get("durationseconds") is not None else 0,
            "end_reason": h.get("endreason"), "active": B(h.get("active")),
            "last_activity": h.get("lastactivity"),
            "reached_end": B(h.get("reachedend")) if h.get("reachedend") is not None else None,
        })
    insert_rows(con, "xtream_session", xtream)
    log(f"xtream_session: {len(xtream)}")

    season_cache = []
    for h in read_jsonl("video/SEASON_METADATA_CACHE.jsonl"):
        fetched = h.get("fetchedat")
        nxt = h.get("nextcheckat")
        if isinstance(fetched, str) and fetched and not fetched.endswith("Z"):
            fetched += "Z"
        if isinstance(nxt, str) and nxt and not nxt.endswith("Z"):
            nxt += "Z"
        season_cache.append({
            "id": h["id"], "tmdb_id": h.get("tmdbid"), "season_number": h.get("seasonnumber"),
            "payload_json": h.get("payloadjson"), "episode_count": h.get("episodecount"),
            "last_air_date": h.get("lastairdate"), "next_air_date": h.get("nextairdate"),
            "show_status": h.get("showstatus"), "fetched_at": fetched, "next_check_at": nxt,
            "complete": B(h.get("complete")), "manual_complete": B(h.get("manualcomplete")),
        })
    insert_rows(con, "season_metadata_cache", season_cache)
    log(f"season_metadata_cache: {len(season_cache)}")

    path_map = defaultdict(list)
    p = os.path.join(EXPORT, "video/SCANSTATE_PROCESSEDPATHS.jsonl")
    if os.path.exists(p):
        for r in rows(p):
            path_map[r["scanstate_id"]].append(r["processedpaths"])
    log(f"scan_state processed path lists: {len(path_map)} states, {sum(len(v) for v in path_map.values())} paths")
    scan_states = []
    for h in read_jsonl("video/SCANSTATE.jsonl"):
        scan_states.append({
            "id": h["id"], "scan_type": h.get("scantype"), "status": h.get("status"),
            "start_time": h.get("starttime"), "end_time": h.get("endtime"),
            "total_files": h.get("totalfiles") if h.get("totalfiles") is not None else 0,
            "processed_files": h.get("processedfiles") if h.get("processedfiles") is not None else 0,
            "batch_size": h.get("batchsize") if h.get("batchsize") is not None else 0,
            "library_path": h.get("librarypath"),
            "processed_paths_json": arr(path_map.get(h["id"], [])),
            "error_message": h.get("errormessage"),
        })
    insert_rows(con, "scan_state", scan_states)
    log(f"scan_state: {len(scan_states)}")

    finish_db(con, VIDEO_DB, "video")
    log(f"video import done in {time.time()-t0:.1f}s")


def import_music():
    con = clear_db(MUSIC_DB, "music")
    t0 = time.time()

    artists = []
    for h in read_jsonl("music/ARTIST.jsonl"):
        artists.append({"id": h["id"], "name": h.get("name") or "", "name_key": h.get("name_key") or ""})
    insert_rows(con, "artist", artists)
    log(f"artist: {len(artists)}")

    albums = []
    for h in read_jsonl("music/ALBUM.jsonl"):
        albums.append({
            "id": h["id"], "name": h.get("name") or "", "artist": h.get("artist") or "",
            "name_key": h.get("name_key") or "", "artist_key": h.get("artist_key") or "",
            "artwork_path": h.get("artwork_path"), "release_date": h.get("release_date"),
        })
    insert_rows(con, "album", albums)
    log(f"album: {len(albums)}")

    songs = []
    for h in read_jsonl("music/SONG.jsonl"):
        songs.append({
            "id": h["id"], "title": h.get("title"), "artist": h.get("artist"), "album": h.get("album"),
            "album_artist": h.get("albumartist"), "track_number": h.get("tracknumber") if h.get("tracknumber") is not None else 0,
            "disc_number": h.get("discnumber") if h.get("discnumber") is not None else 0,
            "date": h.get("date"), "release_date": h.get("releasedate"), "genre": h.get("genre"),
            "lyrics": h.get("lyrics"), "explicit": B(h.get("explicit")),
            "bpm": h.get("bpm") if h.get("bpm") is not None else 0,
            "duration_seconds": h.get("durationseconds") if h.get("durationseconds") is not None else 0,
            "musical_key": h.get("musicalkey"), "key_scale": h.get("keyscale"),
            "gain_db": h.get("gaindb"), "energy": h.get("energy"), "path": h.get("path"),
            "date_added": h.get("dateadded"), "updated_at": h.get("updatedat"),
            "size": h.get("size"), "last_modified": h.get("lastmodified"),
            "musicbrainz_id": h.get("musicbrainzid"), "artwork_path": h.get("artworkpath"),
            "album_id": h.get("albumid"), "artist_id": h.get("artistid"),
        })
    insert_rows(con, "song", songs)
    log(f"song: {len(songs)}")

    song_genres = []
    for h in read_jsonl("music/SONG_GENRES.jsonl"):
        song_genres.append({
            "id": h["id"], "song_id": h["song_id"], "genre_key": h.get("genre_key"),
            "genre_name": h.get("genre_name"), "sort_order": h.get("sort_order") if h.get("sort_order") is not None else 0,
        })
    insert_rows(con, "song_genres", song_genres)
    log(f"song_genres: {len(song_genres)}")

    # Stream the large analysis export to keep memory bounded.
    insert_analysis_sql = (
        "INSERT INTO song_analysis (id, song_id, beat_times_json, segment_features_json, "
        "similar_beats_json, beat_metadata_json, beat_count, average_bpm, analysis_timestamp, status, error_message) "
        "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    )
    batch = []
    n_analysis = 0
    path = os.path.join(EXPORT, "music/SONGANALYSIS.jsonl")
    for h in rows(path):
        batch.append((
            h["id"], h.get("song_id"),
            decode_blob(h.get("beattimesjson")), decode_blob(h.get("segmentfeaturesjson")),
            decode_blob(h.get("similarbeatsjson")), decode_blob(h.get("beatmetadatajson")),
            h.get("beatcount"), h.get("averagebpm"), h.get("analysistimestamp"),
            h.get("status") or "PENDING", h.get("errormessage"),
        ))
        n_analysis += 1
        if len(batch) >= 200:
            con.executemany(insert_analysis_sql, batch)
            batch.clear()
            log(f"song_analysis progress: {n_analysis}")
    if batch:
        con.executemany(insert_analysis_sql, batch)
    log(f"song_analysis: {n_analysis} ({time.time()-t0:.1f}s)")

    enrich = []
    for h in read_jsonl("music/SONGENRICHMENT.jsonl"):
        enrich.append({
            "id": h["id"], "cache_key": h.get("cachekey"), "musicbrainz_id": h.get("musicbrainzid"),
            "artist": h.get("artist"), "title": h.get("title"), "album": h.get("album"),
            "genre": h.get("genre"), "release_date": h.get("releasedate"),
            "bpm": h.get("bpm") if h.get("bpm") is not None else 0,
            "artwork_path": h.get("artworkpath"), "artwork_source": h.get("artworksource"),
            "enriched_at": h.get("enrichedat"), "updated_at": h.get("updatedat"),
        })
    insert_rows(con, "song_enrichment", enrich)
    log(f"song_enrichment: {len(enrich)}")

    playlists = []
    for h in read_jsonl("music/PLAYLIST.jsonl"):
        playlists.append({
            "id": h["id"], "name": h.get("name"), "description": h.get("description"),
            "original_link": h.get("originallink"), "profile_id": h.get("profile_id"),
            "is_global": B(h.get("isglobal")) if h.get("isglobal") is not None else 1,
        })
    insert_rows(con, "playlist", playlists)
    log(f"playlist: {len(playlists)}")

    playlist_songs = []
    seen_ps = set()
    for h in read_jsonl("music/PLAYLIST_SONG.jsonl"):
        key = (h["playlist_id"], h["song_id"])
        if key in seen_ps:
            continue
        seen_ps.add(key)
        playlist_songs.append({"playlist_id": h["playlist_id"], "song_id": h["song_id"]})
    insert_rows(con, "playlist_song", playlist_songs)
    log(f"playlist_song: {len(playlist_songs)}")

    cue_map = defaultdict(list)
    orig_map = defaultdict(list)
    last_map = defaultdict(list)
    genrepool_map = defaultdict(list)
    for fname, ider, val, mp in [
        ("PLAYBACKSTATE_CUE.jsonl", "playbackstate_id", "cue", cue_map),
        ("PLAYBACKSTATE_ORIGINALCUE.jsonl", "playbackstate_id", "originalcue", orig_map),
        ("PLAYBACKSTATE_LASTSONGS.jsonl", "playbackstate_id", "lastsongs", last_map),
        ("PLAYBACKSTATE_DJGENREPOOL.jsonl", "playbackstate_id", "djgenrepool", genrepool_map),
    ]:
        p = os.path.join(EXPORT, "music", fname)
        if os.path.exists(p):
            for r in rows(p):
                mp[r[ider]].append(r[val])
    playback = []
    for h in read_jsonl("music/PLAYBACKSTATE.jsonl"):
        pid = h["id"]
        playback.append({
            "id": pid, "profile_id": h.get("profile_id"), "playing": B(h.get("playing")),
            "current_song_id": h.get("currentsongid"), "current_playlist_id": h.get("currentplaylistid"),
            "song_name": h.get("songname"), "artist_name": h.get("artistname"),
            "current_time": h.get("currenttime") if h.get("currenttime") is not None else 0.0,
            "server_time": h.get("servertime") if h.get("servertime") is not None else 0,
            "duration": h.get("duration") if h.get("duration") is not None else 0.0,
            "volume": h.get("volume") if h.get("volume") is not None else 0.8,
            "shuffle_mode": h.get("shufflemode") or "OFF",
            "last_update_time": h.get("lastupdatetime") if h.get("lastupdatetime") is not None else 0,
            "cue_json": arr(cue_map.get(pid, [])), "cue_index": h.get("cueindex") if h.get("cueindex") is not None else -1,
            "last_songs_json": arr(last_map.get(pid, [])), "original_cue_json": arr(orig_map.get(pid, [])),
            "repeat_mode": h.get("repeatmode") or "OFF",
            "crossfade_duration": h.get("crossfadeduration") if h.get("crossfadeduration") is not None else 0,
            "dj_mode_active": B(h.get("djmodeactive")),
            "original_crossfade_duration": h.get("originalcrossfadeduration") if h.get("originalcrossfadeduration") is not None else 0,
            "dj_genre_pool_json": arr(genrepool_map.get(pid, [])),
            "dj_songs_per_genre": h.get("djsongspergenre") if h.get("djsongspergenre") is not None else 0,
            "dj_crossfade_override": h.get("djcrossfadeoverride") if h.get("djcrossfadeoverride") is not None else -1,
            "dj_strictness": h.get("djstrictness") or "MEDIUM",
            "dj_bpm_min": h.get("djbpmmin") if h.get("djbpmmin") is not None else 0,
            "dj_bpm_max": h.get("djbpmmax") if h.get("djbpmmax") is not None else 0,
            "dj_max_consecutive_by_artist": h.get("djmaxconsecutivebyartist") if h.get("djmaxconsecutivebyartist") is not None else 0,
            "dj_skips_before_genre_change": h.get("djskipsbeforegenrechange") if h.get("djskipsbeforegenrechange") is not None else 1,
            "dj_year_min": h.get("djyearmin") if h.get("djyearmin") is not None else 0,
            "dj_year_max": h.get("djyearmax") if h.get("djyearmax") is not None else 0,
            "dj_next_song_id": h.get("djnextsongid"),
            "dj_entry_time": h.get("djentrytime"), "dj_exit_time": h.get("djexittime"),
            "dj_transition_planned": B(h.get("djtransitionplanned")) if h.get("djtransitionplanned") is not None else None,
            "dj_transition_confidence": h.get("djtransitionconfidence"),
            "dj_transition_crossfade": h.get("djtransitioncrossfade"),
            "dj_transition_rate": h.get("djtransitionrate"),
            "dj_transition_reason": h.get("djtransitionreason"),
        })
    insert_rows(con, "playback_state", playback)
    log(f"playback_state: {len(playback)} cue_rows={sum(len(v) for v in cue_map.values())} orig_rows={sum(len(v) for v in orig_map.values())}")

    history = []
    for h in read_jsonl("music/PLAYBACKHISTORY.jsonl"):
        history.append({
            "id": h["id"], "song_id": h.get("song_id"), "profile_id": h.get("profile_id"),
            "played_at": h.get("playedat"),
        })
    insert_rows(con, "playback_history", history)
    log(f"playback_history: {len(history)}")

    finish_db(con, MUSIC_DB, "music")
    log(f"music import done in {time.time()-t0:.1f}s")


def main():
    log("starting legacy production -> Rust SQLite import")
    import_settings()
    import_video()
    import_music()
    log("ALL IMPORTS COMPLETE")


if __name__ == "__main__":
    main()
