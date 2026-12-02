package Services;

import Models.Video.Video;
import Models.Video.Series;
import Models.Video.MediaFile;
import Models.DTOs.TvShowDTO;
import Models.Video.Genre;
import Models.Video.VideoGenre;
import Models.Video.VideoHistory;
import Models.Video.CollectionEntry;
import Models.Video.SubtitleTrack;
import Models.Video.UserSubtitlePreferences;
import Models.Video.AudioTrack;
import Models.Video.VideoState;
import io.quarkus.narayana.jta.QuarkusTransaction;
import io.quarkus.panache.common.Page;
import io.quarkus.panache.common.Sort;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.persistence.EntityManager;
import jakarta.persistence.PersistenceContext;
import jakarta.persistence.TypedQuery;
import jakarta.transaction.Transactional;
import java.io.File;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.time.LocalDateTime;
import java.util.*;
import java.util.stream.Collectors;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

@ApplicationScoped
public class VideoService {

    private static final Logger LOGGER = LoggerFactory.getLogger(VideoService.class);

    @PersistenceContext(unitName = "video")
    private EntityManager em;

    @Inject
    EnhancedSubtitleMatcher subtitleMatcher;

    @Inject
    SettingsService settingsService;

    @Inject
    VideoMetadataService videoMetadataService;

    @Inject
    VideoEnrichmentWorker videoEnrichmentWorker;

    @Inject
    MediaAnalysisService mediaAnalysisService;

    @Inject
    ThumbnailService thumbnailService;

    @Inject
    VideoStateService videoStateService;

    @Inject
    CollectionService collectionService;

    @Inject
    TranscodingService transcodingService;

    @Inject
    AudioPreferenceEngine audioPreferenceEngine;

    @Inject
    SmartNamingService smartNamingService;

    // ========== CORE VIDEO OPERATIONS ==========
    
    @Transactional
    public List<Video> findAll() {
        return Video.listAll();
    }

    /**
     * Manage-panel TV shows: groups episodes by series title. Must run in a
     * transaction (service layer, not API) so the lazy Video.series association
     * is resolved while building the DTOs.
     */
    @Transactional
    public List<TvShowDTO> findTvShowsForManage(String search) {
        List<Video> episodes = em.createQuery(
                "SELECT v FROM Video v LEFT JOIN FETCH v.series WHERE v.type = 'episode' AND v.seriesTitle IS NOT NULL AND (v.contentType IS NULL OR v.contentType = 'episode')",
                Video.class).getResultList();

        if (search != null && !search.isEmpty()) {
            String lowerSearch = search.toLowerCase();
            episodes = episodes.stream()
                    .filter(v -> (v.title != null && v.title.toLowerCase().contains(lowerSearch)) ||
                                 (v.seriesTitle != null && v.seriesTitle.toLowerCase().contains(lowerSearch)) ||
                                 (v.filename != null && v.filename.toLowerCase().contains(lowerSearch)))
                    .collect(Collectors.toList());
        }

        Map<String, List<Video>> grouped = episodes.stream()
                .collect(Collectors.groupingBy(v -> v.seriesTitle));

        return grouped.entrySet().stream()
                .map(entry -> new TvShowDTO(entry.getKey(), entry.getValue()))
                .sorted((a, b) -> a.seriesTitle.compareToIgnoreCase(b.seriesTitle))
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> findActive() {
        return Video.list("isActive", true);
    }

    @Transactional
    public long countActive() {
        return Video.count("isActive", true);
    }

    @Transactional
    public Video findById(Long id) {
        return Video.findById(id);
    }

    @Transactional
    public List<Video> findBySeries(String seriesTitle) {
        return Video.list("seriesTitle = ?1 and type = ?2 and (contentType is null or contentType = 'episode')", seriesTitle, "episode");
    }

    @Transactional
    public List<Video> findBySeriesAndSeason(String seriesTitle, Integer seasonNumber) {
        return Video.list("seriesTitle = ?1 and seasonNumber = ?2 and type = ?3 and (contentType is null or contentType = 'episode')", seriesTitle, seasonNumber, "episode");
    }

    @Transactional
    public List<Video> findBySeriesAndSeasonAndEpisode(String seriesTitle, Integer seasonNumber, Integer episodeNumber) {
        return Video.list("seriesTitle = ?1 and seasonNumber = ?2 and episodeNumber = ?3 and type = ?4 and (contentType is null or contentType = 'episode')", 
            seriesTitle, seasonNumber, episodeNumber, "episode");
    }

    @Transactional
    public void updateAudioTrackPreference(Long videoId, Long trackId, String language) {
        Video video = Video.findById(videoId);
        if (video != null) {
            video.defaultAudioTrackId = trackId;
            if (language != null) {
                video.preferredAudioLanguage = language;
            }
            video.persist();

            // The language preference is a property of the show, not of one file:
            // without this every episode of a multi-language series fell back to
            // "eng" and the viewer re-picked the audio track on every episode.
            // Clearing the siblings' per-row track id lets the auto-selection run
            // again with the new language instead of keeping an old choice.
            if (language != null && video.seriesTitle != null && video.type != null
                    && "episode".equalsIgnoreCase(video.type)) {
                int updated = Video.update(
                        "preferredAudioLanguage = ?1, defaultAudioTrackId = null where seriesTitle = ?2 "
                                + "and LOWER(type) = 'episode' and id <> ?3",
                        language, video.seriesTitle, video.id);
                LOGGER.debug("Propagated preferred audio language {} to {} other episode(s) of {}",
                        language, updated, video.seriesTitle);
            }
        }
    }

    @Transactional
    public void persistVideo(Video video) {
        video.persist();
    }

    @Transactional(Transactional.TxType.REQUIRES_NEW)
    public List<Long> findAllVideoIds() {
        return em.createQuery("SELECT v.id FROM Video v ORDER BY v.id", Long.class)
                .getResultList();
    }

    // ========== AI SUBTITLE QUERIES ==========

    @Transactional
    public List<Video> findVideosWithAiSubtitles(int page, int limit) {
        return Video.find("SELECT DISTINCT v FROM Video v JOIN v.subtitleTracks st WHERE st.isAiGenerated = true ORDER BY v.dateAdded DESC")
                .page(Page.of(page, limit))
                .list();
    }

    @Transactional
    public long countVideosWithAiSubtitles() {
        return Video.count("SELECT COUNT(DISTINCT v) FROM Video v JOIN v.subtitleTracks st WHERE st.isAiGenerated = true");
    }

    @Transactional
    public List<Video> findAllPaginated(int page, int limit, String search, String filter) {
        StringBuilder query = new StringBuilder("SELECT v FROM Video v");
        java.util.List<String> conditions = new java.util.ArrayList<>();
        java.util.Map<String, Object> params = new java.util.HashMap<>();

        if (filter != null) {
            switch (filter) {
                case "no-ai":
                    query.append(" WHERE v.id NOT IN (SELECT DISTINCT st.video.id FROM SubtitleTrack st WHERE st.isAiGenerated = true)");
                    break;
                case "no-subs":
                    query.append(" WHERE v.hasSubtitles = false OR v.hasSubtitles IS NULL");
                    break;
            }
        }

        if (search != null && !search.trim().isEmpty()) {
            String hasWhere = query.toString().toUpperCase().contains("WHERE") ? " AND" : " WHERE";
            query.append(hasWhere).append(" (LOWER(v.title) LIKE :search OR LOWER(v.filename) LIKE :search)");
            params.put("search", "%" + search.toLowerCase() + "%");
        }

        query.append(" ORDER BY v.dateAdded DESC");

        jakarta.persistence.Query q = em.createQuery(query.toString(), Video.class);
        for (java.util.Map.Entry<String, Object> entry : params.entrySet()) {
            q.setParameter(entry.getKey(), entry.getValue());
        }
        q.setFirstResult(page * limit);
        q.setMaxResults(limit);
        return q.getResultList();
    }

    @Transactional
    public long countAllPaginated(String search, String filter) {
        StringBuilder query = new StringBuilder("SELECT COUNT(v) FROM Video v");
        if (filter != null) {
            switch (filter) {
                case "no-ai":
                    query.append(" WHERE v.id NOT IN (SELECT DISTINCT st.video.id FROM SubtitleTrack st WHERE st.isAiGenerated = true)");
                    break;
                case "no-subs":
                    query.append(" WHERE v.hasSubtitles = false OR v.hasSubtitles IS NULL");
                    break;
            }
        }
        if (search != null && !search.trim().isEmpty()) {
            String hasWhere = query.toString().toUpperCase().contains("WHERE") ? " AND" : " WHERE";
            query.append(hasWhere).append(" (LOWER(v.title) LIKE :search OR LOWER(v.filename) LIKE :search)");
            jakarta.persistence.Query q = em.createQuery(query.toString());
            q.setParameter("search", "%" + search.toLowerCase() + "%");
            return (long) q.getSingleResult();
        }
        return (long) em.createQuery(query.toString()).getSingleResult();
    }

    // ========== SHOW/SERIES QUERIES FOR AI SUBTITLES ==========

    @Transactional
    public List<Object[]> findAllShowsWithAiStats(String search, String filter) {
        // Returns [seriesTitle, totalEpisodes, episodesWithAiSubtitles, episodesWithAnySubtitles]
        StringBuilder query = new StringBuilder(
            "SELECT v.seriesTitle, COUNT(v), " +
            "(SELECT COUNT(DISTINCT st2.video.id) FROM SubtitleTrack st2 WHERE st2.video.seriesTitle = v.seriesTitle AND st2.isAiGenerated = true), " +
            "SUM(CASE WHEN v.hasSubtitles = true THEN 1 ELSE 0 END) " +
            "FROM Video v WHERE v.type = 'episode' AND v.seriesTitle IS NOT NULL");

        java.util.Map<String, Object> params = new java.util.HashMap<>();

        if (search != null && !search.trim().isEmpty()) {
            query.append(" AND LOWER(v.seriesTitle) LIKE :search");
            params.put("search", "%" + search.toLowerCase() + "%");
        }

        if ("no-ai".equals(filter)) {
            query.append(" AND v.id NOT IN (SELECT DISTINCT st.video.id FROM SubtitleTrack st WHERE st.isAiGenerated = true)");
        } else if ("no-subs".equals(filter)) {
            query.append(" AND (v.hasSubtitles = false OR v.hasSubtitles IS NULL)");
        }

        query.append(" GROUP BY v.seriesTitle ORDER BY v.seriesTitle");

        jakarta.persistence.Query q = em.createQuery(query.toString());
        for (java.util.Map.Entry<String, Object> entry : params.entrySet()) {
            q.setParameter(entry.getKey(), entry.getValue());
        }
        return q.getResultList();
    }

    @Transactional
    public List<Video> findEpisodesForShow(String seriesTitle, int page, int limit, String search, String filter) {
        StringBuilder query = new StringBuilder("SELECT v FROM Video v WHERE v.type = 'episode' AND v.seriesTitle = :seriesTitle AND (v.contentType IS NULL OR v.contentType = 'episode')");
        java.util.Map<String, Object> params = new java.util.HashMap<>();
        params.put("seriesTitle", seriesTitle);

        if (search != null && !search.trim().isEmpty()) {
            query.append(" AND (LOWER(v.title) LIKE :search OR LOWER(v.episodeTitle) LIKE :search OR LOWER(v.filename) LIKE :search)");
            params.put("search", "%" + search.toLowerCase() + "%");
        }

        if ("no-ai".equals(filter)) {
            query.append(" AND v.id NOT IN (SELECT DISTINCT st.video.id FROM SubtitleTrack st WHERE st.isAiGenerated = true)");
        } else if ("no-subs".equals(filter)) {
            query.append(" AND (v.hasSubtitles = false OR v.hasSubtitles IS NULL)");
        }

        query.append(" ORDER BY v.seasonNumber, v.episodeNumber");

        jakarta.persistence.Query q = em.createQuery(query.toString(), Video.class);
        for (java.util.Map.Entry<String, Object> entry : params.entrySet()) {
            q.setParameter(entry.getKey(), entry.getValue());
        }
        q.setFirstResult(page * limit);
        q.setMaxResults(limit);
        return q.getResultList();
    }

    @Transactional
    public long countEpisodesForShow(String seriesTitle, String search, String filter) {
        StringBuilder query = new StringBuilder("SELECT COUNT(v) FROM Video v WHERE v.type = 'episode' AND v.seriesTitle = :seriesTitle AND (v.contentType IS NULL OR v.contentType = 'episode')");

        if (search != null && !search.trim().isEmpty()) {
            query.append(" AND (LOWER(v.title) LIKE :search OR LOWER(v.episodeTitle) LIKE :search OR LOWER(v.filename) LIKE :search)");
        }

        if ("no-ai".equals(filter)) {
            query.append(" AND v.id NOT IN (SELECT DISTINCT st.video.id FROM SubtitleTrack st WHERE st.isAiGenerated = true)");
        } else if ("no-subs".equals(filter)) {
            query.append(" AND (v.hasSubtitles = false OR v.hasSubtitles IS NULL)");
        }

        jakarta.persistence.Query q = em.createQuery(query.toString());
        q.setParameter("seriesTitle", seriesTitle);
        return (long) q.getSingleResult();
    }

    @Transactional
    public Video find(Long id) {
        Video video = Video.findById(id);
        
        if (video != null) {
            // Initialize ALL lazy collections used in templates
            org.hibernate.Hibernate.initialize(video.genres);
            org.hibernate.Hibernate.initialize(video.directors);
            org.hibernate.Hibernate.initialize(video.writers);
            org.hibernate.Hibernate.initialize(video.cast);
            org.hibernate.Hibernate.initialize(video.productionCompanies);
            org.hibernate.Hibernate.initialize(video.networks);
            org.hibernate.Hibernate.initialize(video.akas);
            org.hibernate.Hibernate.initialize(video.keywords);
            org.hibernate.Hibernate.initialize(video.audioTracks);
            org.hibernate.Hibernate.initialize(video.subtitleTracks);
        }
        
        if (video != null && (video.duration == null || video.duration <= 0)) {
            probeVideoMetadata(video);
        }
        return video;
    }

    @Transactional
    public void probeVideoMetadata(Video video) {
        if (video == null || video.id == null || video.path == null) return;
        
        // Re-fetch to avoid "Detached Entity" error and ensure we have the latest data
        Video managedVideo = Video.findById(video.id);
        if (managedVideo == null) return;
        
        // Skip if already probed by another thread
        if (managedVideo.videoCodec != null && managedVideo.duration > 0) return;

        mediaAnalysisService.analyze(managedVideo);
        
        managedVideo.persist();
        
        // Update the passed object as well for immediate use
        video.videoCodec = managedVideo.videoCodec;
        video.audioCodec = managedVideo.audioCodec;
        video.duration = managedVideo.duration;
        video.resolution = managedVideo.resolution;
        video.displayResolution = managedVideo.displayResolution;
    }


    @Transactional
    public List<Video> findByIds(List<Long> ids) {
        if (ids == null || ids.isEmpty()) {
            return Collections.emptyList();
        }
        return Video.find("id IN ?1", ids).list();
    }

    @Transactional
    public Video persist(Video video) {
        if (video.dateAdded == null) {
            video.dateAdded = LocalDateTime.now();
        }
        video.dateModified = LocalDateTime.now();
        video.persist();
        return video;
    }

    @Transactional
    public void delete(Video video) {
        if (video != null) {
            video.delete();
        }
    }

    @Transactional
    public void deleteSeries(String seriesTitle) {
        if (seriesTitle == null || seriesTitle.isBlank()) return;
        List<Video> episodes = findEpisodesForSeries(seriesTitle);
        for (Video v : episodes) {
            VideoHistory.delete("mediaFile.path = ?1", v.path);
            CollectionEntry.delete("video.id = ?1", v.id);
            VideoState.delete("video.id = ?1", v.id);
            VideoGenre.delete("video.id = ?1", v.id);

            MediaFile mf = MediaFile.find("path", v.path).firstResult();
            if (mf != null) {
                mf.delete();
            }
            v.delete();
        }
        LOGGER.info("Deleted all episodes and media files for series: {}", seriesTitle);
    }

    // ========== TYPE-SPECIFIC QUERIES ==========

    @Transactional
    public List<Video> findMovies() {
        return findByType("movie");
    }

    @Transactional
    public List<Video> findEpisodes() {
        return Video.list("type = ?1 and isActive = ?2 and (contentType is null or contentType = 'episode')",
                         Sort.by("releaseYear", Sort.Direction.Descending), "episode", true);
    }

    /**
     * Startup backfill: reclassifies already-imported extras (PV/trailer/menu/
     * textless OP-ED/music-video/LOOKBACK/recap/encyclopedia/bonus files that were
     * parsed as real episodes) as contentType="extra" with episodeNumber=0.
     *
     * Self-terminating: only scans rows still marked as regular episodes
     * (contentType IS NULL OR 'episode'), so once extras are reclassified the query
     * returns nothing on subsequent boots. Idempotent and reversible — no rows or
     * files are deleted; a full library rescan re-runs the same detection.
     */
    @Transactional
    public int reclassifyExtras() {
        List<Video> candidates = Video.list("type = ?1 and (contentType is null or contentType = 'episode')", "episode");
        int reclassified = 0;
        for (Video v : candidates) {
            try {
                if (smartNamingService.isExtrasFile(v.filename)) {
                    v.contentType = "extra";
                    v.episodeNumber = 0;
                    v.persist();
                    reclassified++;
                    LOGGER.info("Reclassified as extra: {} (id={})", v.filename, v.id);
                }
            } catch (Exception e) {
                LOGGER.warn("Extras reclassification skipped for {} (id={}): {}", v.filename, v.id, e.getMessage());
            }
        }
        if (reclassified > 0) {
            LOGGER.info("Extras backfill: reclassified {} of {} episode rows", reclassified, candidates.size());
        }
        return reclassified;
    }

    /**
     * Phase 3 startup backfill for absolute episode numbering: rows imported
     * before per-season lengths existed still carry legacy absolute
     * (series-wide) episode numbers. Re-runs the current naming detection
     * (now provider-backed via SeasonLengthProvider beans) against each
     * eligible row and writes ONLY seasonNumber/episodeNumber when the
     * recomputed values differ.
     *
     * <p>Self-terminating and idempotent: once a row is remapped, a second
     * pass recomputes the same season-relative values, so
     * {@link #absoluteBackfillTarget} returns null and nothing is written.
     * Rows with manual season/episode flags are never touched, rows whose
     * recomputed values are null are skipped, and per-row failures never
     * abort the pass.
     *
     * @return number of rows whose season/episode were rewritten
     */
    public int backfillAbsoluteNumbering() {
        Path rootPath = null;
        try {
            String libPathStr = settingsService.getOrCreateSettings().getVideoLibraryPath();
            if (libPathStr != null && !libPathStr.isBlank()) {
                rootPath = Paths.get(libPathStr);
            }
        } catch (Exception e) {
            LOGGER.warn("Absolute backfill: could not load library root, using filename fallback: {}", e.getMessage());
        }
        return backfillAbsoluteNumberingVideo(rootPath);
    }

    /** Per-row outcome codes for {@link #backfillAbsoluteNumberingVideo(Path)}. */
    static final int BACKFILL_IGNORED = 0;
    static final int BACKFILL_SCANNED = 1;
    static final int BACKFILL_MANUAL = 2;
    static final int BACKFILL_CHANGED = 3;

    /**
     * Runs the absolute-numbering pass one row per transaction.
     *
     * <p>Deliberately NOT annotated {@code @Transactional}: a full pass over a
     * large library needs far more than the 5 minute Narayana default
     * transaction timeout. Running it in a single transaction made the
     * transaction reaper cancel the pass mid-flight (ARJUNA012108 "atomic
     * action ... aborting with 1 threads active"), which closed the connection
     * and poisoned every remaining row with "Connection is closed" /
     * "Failing fast as the transaction has rolled back". Each row now gets its
     * own short transaction, so one slow or failing row can never abort the
     * pass and no intermediate state is kept across rows.
     */
    public int backfillAbsoluteNumberingVideo(Path rootPath) {
        final List<Long> candidateIds;
        try {
            candidateIds = QuarkusTransaction.requiringNew().call(() ->
                    Video.find("select v.id from Video v where v.type = ?1 and (v.contentType is null or v.contentType = 'episode')", "episode")
                            .project(Long.class)
                            .list());
        } catch (Exception e) {
            LOGGER.error("Absolute backfill: could not list episode rows, pass skipped", e);
            return 0;
        }

        int scanned = 0;
        int changed = 0;
        int skippedManual = 0;
        for (Long id : candidateIds) {
            try {
                int outcome = QuarkusTransaction.requiringNew()
                        .call(() -> backfillAbsoluteNumberingRow(id, rootPath));
                if (outcome == BACKFILL_IGNORED) {
                    continue;
                }
                scanned++;
                if (outcome == BACKFILL_CHANGED) {
                    changed++;
                } else if (outcome == BACKFILL_MANUAL) {
                    skippedManual++;
                }
            } catch (Exception e) {
                LOGGER.warn("Absolute backfill skipped for row id={}: {}", id, e.getMessage());
            }
        }
        LOGGER.info("Absolute backfill: scanned {} episode row(s), changed {}, skipped-manual {}",
                scanned, changed, skippedManual);
        return changed;
    }

    /**
     * Recomputes absolute numbering for a single row inside its own
     * transaction. Never called from inside a transaction.
     *
     * @return one of the {@code BACKFILL_*} outcome codes
     */
    int backfillAbsoluteNumberingRow(Long id, Path rootPath) {
        Video v = Video.findById(id);
        if (v == null || v.seasonNumber == null || v.episodeNumber == null) {
            return BACKFILL_IGNORED;
        }
        if (v.seasonManuallyEdited || v.episodeManuallyEdited) {
            return BACKFILL_MANUAL;
        }
        MediaFile mf = MediaFile.find("path", v.path).firstResult();
        if (mf == null || v.path == null) {
            return BACKFILL_SCANNED;
        }
        Path path;
        try {
            path = Paths.get(v.path);
        } catch (Exception e) {
            LOGGER.warn("Absolute backfill skipped for row id={}: unparseable path: {}", v.id, e.getMessage());
            return BACKFILL_SCANNED;
        }
        String filename = path.getFileName() != null ? path.getFileName().toString() : v.filename;
        if (filename == null) {
            return BACKFILL_SCANNED;
        }
        // Library-relative path (same relativization the scan path uses)
        // so folder context is preserved; filename-only fallback otherwise.
        String relativePath = filename;
        try {
            if (rootPath != null && path.startsWith(rootPath)) {
                relativePath = rootPath.relativize(path).toString();
            }
        } catch (Exception e) {
            LOGGER.warn("Absolute backfill: could not relativize {} against library root: {}", v.path, e.getMessage());
        }
        SmartNamingService.NamingResult res =
                smartNamingService.detectSmartNames(mf, filename, relativePath, null, null, null, null, null, null);
        if (res == null || res.season == null || res.episode == null) {
            return BACKFILL_SCANNED;
        }
        int[] target = absoluteBackfillTarget(v.seasonNumber, v.episodeNumber,
                res.season, res.episode, v.seasonManuallyEdited, v.episodeManuallyEdited);
        if (target == null) {
            return BACKFILL_SCANNED;
        }
        v.seasonNumber = target[0];
        v.episodeNumber = target[1];
        v.persist();
        LOGGER.info("Absolute backfill: remapped {} (id={}) to S{}E{}", v.filename, v.id, target[0], target[1]);
        return BACKFILL_CHANGED;
    }

    /**
     * Phase 3 pure decision for one backfill row: returns the
     * {season, episode} to write, or null when the row must be left alone
     * (manual flags set, any value null, or recomputed values identical to
     * the stored ones — the latter is what makes re-runs no-ops).
     * Offline-testable: no DB access, never throws.
     */
    static int[] absoluteBackfillTarget(Integer oldSeason, Integer oldEpisode,
            Integer newSeason, Integer newEpisode,
            boolean seasonManuallyEdited, boolean episodeManuallyEdited) {
        if (seasonManuallyEdited || episodeManuallyEdited) {
            return null;
        }
        if (oldSeason == null || oldEpisode == null || newSeason == null || newEpisode == null) {
            return null;
        }
        if (oldSeason.equals(newSeason) && oldEpisode.equals(newEpisode)) {
            return null;
        }
        return new int[]{newSeason, newEpisode};
    }

    /**
     * Phase 4b: validates and persists the per-show absolute-numbering
     * override on the Series entity. Blank JSON clears the override.
     *
     * @throws IllegalArgumentException with a user-facing message when the
     *         JSON is invalid or the series row is missing (and there is
     *         something to store)
     */
    @Transactional
    public void updateSeriesAbsoluteOverride(String seriesTitle, String absoluteSeasonLengths, Boolean forceAbsoluteNumbering) {
        if (seriesTitle == null || seriesTitle.isBlank()) {
            throw new IllegalArgumentException("Series title is required");
        }
        String normalized = (absoluteSeasonLengths == null || absoluteSeasonLengths.isBlank())
                ? null : absoluteSeasonLengths.trim();
        if (normalized != null && MetadataSeasonLengthProvider.parseAndValidateOverride(normalized) == null) {
            throw new IllegalArgumentException(
                    "Invalid absoluteSeasonLengths: expected JSON like {\"1\":25,\"2\":25} "
                    + "with seasons contiguous from 1 and positive episode counts");
        }
        Series series = Series.find("title", seriesTitle).firstResult();
        if (series == null) {
            if (normalized == null && forceAbsoluteNumbering == null) {
                return;
            }
            throw new IllegalArgumentException("Series not found: " + seriesTitle);
        }
        series.absoluteSeasonLengths = normalized;
        series.forceAbsoluteNumbering = forceAbsoluteNumbering;
        series.persist();
        LOGGER.info("Updated absolute-numbering override for series '{}': force={}", seriesTitle, forceAbsoluteNumbering);
    }

    @Transactional
    public List<Video> findDocumentaries() {
        return findByType("documentary");
    }

    @Transactional
    public List<Video> findShorts() {
        return findByType("short");
    }

    private List<Video> findByType(String type) {
        return Video.list("type = ?1 and isActive = ?2", Sort.by("releaseYear", Sort.Direction.Descending), type, true);
    }

    // ========== SERIES/SPECIFIC QUERIES ==========

    @Transactional
    public List<String> findAllSeriesTitles() {
        return em.createQuery("SELECT DISTINCT v.seriesTitle FROM Video v WHERE v.type = 'episode' AND v.seriesTitle IS NOT NULL AND (v.contentType IS NULL OR v.contentType = 'episode')", String.class)
                .getResultList()
                .stream()
                .sorted()
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Integer> findSeasonNumbersForSeries(String seriesTitle) {
        List<Integer> seasons = Video.<Video>list("type = ?1 and seriesTitle = ?2 and isActive = ?3 and (contentType is null or contentType = 'episode')", "episode", seriesTitle, true)
                .stream()
                .map(v -> v.seasonNumber != null ? v.seasonNumber : 1)
                .distinct()
                .sorted()
                .collect(Collectors.toList());
                
        if (seasons.isEmpty()) {
            // Check if there are any episodes at all for this series
            long count = Video.count("type = ?1 and seriesTitle = ?2 and isActive = ?3 and (contentType is null or contentType = 'episode')", "episode", seriesTitle, true);
            if (count > 0) {
                return Collections.singletonList(1);
            }
        }
        return seasons;
    }

    @Transactional
    public List<Video> findEpisodesForSeason(String seriesTitle, Integer seasonNumber) {
        if (seasonNumber == null) {
            return Video.list("type = ?1 and seriesTitle = ?2 and seasonNumber is null and (folder is null or folder = '') and isActive = ?3 and (contentType is null or contentType = 'episode')",
                             Sort.by("episodeNumber", Sort.Direction.Ascending),
                             "episode", seriesTitle, true);
        }
        return Video.list("type = ?1 and seriesTitle = ?2 and seasonNumber = ?3 and (folder is null or folder = '') and isActive = ?4 and (contentType is null or contentType = 'episode')",
                         Sort.by("episodeNumber", Sort.Direction.Ascending),
                         "episode", seriesTitle, seasonNumber, true);
    }

    @Transactional
    public List<String> findSubFoldersForSeason(String seriesTitle, Integer seasonNumber) {
        String query = "SELECT DISTINCT v.folder FROM Video v WHERE v.type = 'episode' AND v.seriesTitle = ?1 AND v.seasonNumber = ?2 AND v.folder is not null AND v.folder <> '' AND v.isActive = ?3 AND (v.contentType IS NULL OR v.contentType = 'episode') ORDER BY v.folder";
        return em.createQuery(query, String.class)
                .setParameter(1, seriesTitle)
                .setParameter(2, seasonNumber)
                .setParameter(3, true)
                .getResultList();
    }

    @Transactional
    public List<Video> findEpisodesForSeasonAndFolder(String seriesTitle, Integer seasonNumber, String folder) {
        if (folder == null || folder.isEmpty()) {
            return findEpisodesForSeason(seriesTitle, seasonNumber);
        }
        if (seasonNumber == null) {
            return Video.list("type = ?1 and seriesTitle = ?2 and seasonNumber is null and folder = ?3 and isActive = ?4 and (contentType is null or contentType = 'episode')",
                             Sort.by("episodeNumber", Sort.Direction.Ascending),
                             "episode", seriesTitle, folder, true);
        }
        return Video.list("type = ?1 and seriesTitle = ?2 and seasonNumber = ?3 and folder = ?4 and isActive = ?5 and (contentType is null or contentType = 'episode')",
                         Sort.by("episodeNumber", Sort.Direction.Ascending),
                         "episode", seriesTitle, seasonNumber, folder, true);
    }

    @Transactional
    public long countEpisodesInFolder(String seriesTitle, Integer seasonNumber, String folder) {
        if (folder == null || folder.isEmpty()) return 0;
        if (seasonNumber == null) {
            return Video.count("type = ?1 and seriesTitle = ?2 and seasonNumber is null and folder = ?3 and isActive = ?4 and (contentType is null or contentType = 'episode')",
                              "episode", seriesTitle, folder, true);
        }
        return Video.count("type = ?1 and seriesTitle = ?2 and seasonNumber = ?3 and folder = ?4 and isActive = ?5 and (contentType is null or contentType = 'episode')",
                          "episode", seriesTitle, seasonNumber, folder, true);
    }

    @Transactional
    public List<Video> findEpisodesForContentType(String seriesTitle, String contentType) {
        // Content type episodes may be null-season (e.g. SP01) OR season-anchored
        // (e.g. S10X01 specials that keep their season but have contentType = "special").
        // Guard: regular episodes carry contentType = "episode" — only match null-season
        // ones for that value, otherwise this would return every episode of the series.
        return Video.list("type = ?1 and seriesTitle = ?2 and contentType = ?3 and isActive = ?4 and (seasonNumber is null or contentType <> 'episode')",
                         Sort.by("seasonNumber", Sort.Direction.Ascending)
                         .and("episodeNumber", Sort.Direction.Ascending),
                         "episode", seriesTitle, contentType, true);
    }

    @Transactional
    public List<Video> findEpisodesForSeries(String seriesTitle) {
        return Video.list("type = ?1 and seriesTitle = ?2 and isActive = ?3 and (contentType is null or contentType = 'episode')",
                         Sort.by("seasonNumber", Sort.Direction.Ascending)
                         .and("episodeNumber", Sort.Direction.Ascending),
                         "episode", seriesTitle, true);
    }

    @Transactional
    public String getSeriesSynopsis(String seriesTitle) {
        if (seriesTitle == null || seriesTitle.isBlank()) {
            return "";
        }
        try {
            Models.Video.Series series = Models.Video.Series.find("title", seriesTitle).firstResult();
            if (series != null) {
                String synopsis = series.description != null ? series.description : series.overview;
                if (synopsis != null && !synopsis.isBlank()) {
                    return synopsis;
                }
            }
        } catch (Exception e) {
            LOGGER.debug("Could not load synopsis for series '{}': {}", seriesTitle, e.getMessage());
        }
        return "";
    }

    @Transactional
    public Path getSeriesFolderPath(String seriesTitle) {
        Video episode = Video.find("seriesTitle = ?1 and isActive = true", seriesTitle)
            .firstResult();
        if (episode == null || episode.path == null) {
            return null;
        }
        
        Path episodePath = Paths.get(episode.path);
        Path parent = episodePath.getParent();
        if (parent == null) {
            return null;
        }
        return parent.getParent();
    }

    @Transactional
    public Path getSeasonFolderPath(String seriesTitle, Integer seasonNumber) {
        Video episode = Video.find("seriesTitle = ?1 and seasonNumber = ?2 and isActive = true",
            seriesTitle, seasonNumber).firstResult();
        if (episode == null || episode.path == null) {
            return null;
        }
        
        Path episodePath = Paths.get(episode.path);
        Path parent = episodePath.getParent();
        return parent;
    }

    @Transactional
    public Path getSeasonFolderPathFallback(String seriesTitle, Integer seasonNumber) {
        Video episode = Video.find("seriesTitle = ?1 and isActive = true", seriesTitle)
            .firstResult();
        if (episode == null || episode.path == null) {
            return null;
        }
        
        Path episodePath = Paths.get(episode.path);
        Path seriesFolder = episodePath.getParent().getParent();
        String seasonFolderName = "Season " + seasonNumber;
        return seriesFolder.resolve(seasonFolderName);
    }


    // ========== GENRE-BASED QUERIES ==========

    @Transactional
    public List<Video> findByGenre(String genreSlug, int page, int limit) {
        // Find genre by slug
        Genre genre = Genre.find("slug", genreSlug).firstResult();
        if (genre == null) {
            return Collections.emptyList();
        }

        // 1. Find movies via VideoGenre join table (existing behavior)
        int offset = (page - 1) * limit;
        
        String movieQuery = "SELECT DISTINCT v FROM Video v JOIN VideoGenre vg ON v.id = vg.video.id WHERE vg.genre.id = :genreId AND v.isActive = :isActive ORDER BY vg.relevance DESC, v.popularityScore DESC";
        
        List<Video> movieResults = em.createQuery(movieQuery, Video.class)
                .setParameter("genreId", genre.id)
                .setParameter("isActive", true)
                .setFirstResult(offset)
                .setMaxResults(limit)
                .getResultStream()
                .collect(Collectors.toList());

        // 2. Also find episodes whose Series entity has matching genres
        String genreName = genre.name;
        List<Video> episodeResults = new ArrayList<>();
        // Use MEMBER OF for @ElementCollection
        String seriesQuery = "SELECT s FROM Series s WHERE :genreName MEMBER OF s.genres";
        List<Models.Video.Series> seriesWithGenre = em.createQuery(seriesQuery, Models.Video.Series.class)
            .setParameter("genreName", genreName)
            .getResultList();

        // For each matching Series, find active episodes
        if (!seriesWithGenre.isEmpty()) {
            List<String> seriesTitles = seriesWithGenre.stream()
                .map(s -> s.title)
                .filter(t -> t != null && !t.isBlank())
                .collect(Collectors.toList());

            if (!seriesTitles.isEmpty()) {
                String episodeQuery = "SELECT v FROM Video v WHERE v.isActive = :isActive AND v.type = 'episode' AND v.seriesTitle IN :seriesTitles";
                List<Video> allEpisodes = em.createQuery(episodeQuery, Video.class)
                    .setParameter("isActive", true)
                    .setParameter("seriesTitles", seriesTitles)
                    .getResultList();

                // Deduplicate by seriesTitle (one show per series)
                Set<String> seenSeries = new HashSet<>();
                for (Video ep : allEpisodes) {
                    String key = ep.seriesTitle != null ? ep.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "") : String.valueOf(ep.id);
                    if (seenSeries.add(key)) {
                        episodeResults.add(ep);
                    }
                }
            }
        }

        // 3. Merge: movie results first, then episode results (deduped by video.id)
        Set<Long> seenIds = new HashSet<>();
        List<Video> merged = new ArrayList<>();
        for (Video v : movieResults) {
            if (v.id != null && seenIds.add(v.id)) {
                merged.add(v);
            }
        }
        for (Video v : episodeResults) {
            if (v.id != null && seenIds.add(v.id)) {
                merged.add(v);
            }
        }

        // Apply pagination to merged results
        return merged.stream()
            .skip(offset)
            .limit(limit)
            .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> findByMultipleGenres(List<String> genreSlugs, int page, int limit) {
        if (genreSlugs == null || genreSlugs.isEmpty()) {
            return Collections.emptyList();
        }

        // Build query for multiple genres
        StringBuilder whereClause = new StringBuilder("WHERE v.isActive = ?1 AND (");
        List<Object> params = new ArrayList<>();
        
        for (int i = 0; i < genreSlugs.size(); i++) {
            if (i > 0) {
                whereClause.append(" OR ");
            }
            whereClause.append("EXISTS (SELECT 1 FROM VideoGenre vg JOIN Genre g ON vg.genre.id = g.id WHERE vg.video.id = v.id AND g.slug = ?").append(i + 2);
            params.add(genreSlugs.get(i));
        }
        whereClause.append(")");

        String query = "SELECT DISTINCT v FROM Video v JOIN VideoGenre vg ON v.id = vg.video.id " + whereClause +
                        " ORDER BY v.popularityScore DESC, v.releaseYear DESC";

        TypedQuery<Video> typedQuery = em.createQuery(query, Video.class);
        typedQuery.setParameter(1, true);  // isActive = ?1
        
        // Add genre slug parameters
        for (int i = 0; i < params.size(); i++) {
            typedQuery.setParameter(i + 2, params.get(i));
        }
        
        return typedQuery
                .setFirstResult((page - 1) * limit)
                .setMaxResults(limit)
                .getResultStream()
                .collect(Collectors.toList());
    }

    @Transactional
    public Map<String, List<Video>> getAllGenreCarousels(Long userId, int itemsPerGenre) {
        Map<String, List<Video>> carousels = new HashMap<>();
        List<Genre> activeGenres = Genre.list("isActive = ?1", Sort.by("sortOrder", Sort.Direction.Ascending), true);

        for (Genre genre : activeGenres) {
            List<Video> genreVideos = findByGenre(genre.slug, 1, itemsPerGenre);
            if (!genreVideos.isEmpty()) {
                carousels.put(genre.name, genreVideos);
            }
        }

        return carousels;
    }

    // ========== DISCOVERY AND BROWSING ==========

    @Transactional
    public List<Video> findTrending(int limit) {
        return Video.<Video>list("isActive = ?1", Sort.by("popularityScore", Sort.Direction.Descending), true)
                .stream()
                .limit(limit)
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> findAddedSince(LocalDateTime since, int limit) {
        return Video.<Video>list("dateAdded > ?1 AND isActive = ?2", Sort.by("dateAdded", Sort.Direction.Descending), since, true)
                .stream()
                .limit(limit)
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> findNewlyAdded(int days, int limit) {
        LocalDateTime cutoff = LocalDateTime.now().minusDays(days);
        return Video.<Video>list("dateAdded >= ?1 AND isActive = ?2", Sort.by("dateAdded", Sort.Direction.Descending), cutoff, true)
                .stream()
                .limit(limit)
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> findHighlyRated(double minRating, int limit) {
        return Video.<Video>list("isActive = ?1 AND imdbRating >= ?2", Sort.by("imdbRating", Sort.Direction.Descending), true, minRating)
                .stream()
                .limit(limit)
                .collect(Collectors.toList());
    }

    @Transactional
    public Video findNextEpisode(Video current) {
        if (current == null || current.seriesTitle == null || !"episode".equalsIgnoreCase(current.type)) {
            return null;
        }

        // Try to find next episode in same season
        Video next = Video.<Video>find("seriesTitle = ?1 AND seasonNumber = ?2 AND episodeNumber > ?3 AND (folder is null or folder = '') AND isActive = true AND (contentType is null or contentType = 'episode')",
                Sort.by("episodeNumber", Sort.Direction.Ascending),
                current.seriesTitle, current.seasonNumber, current.episodeNumber).firstResult();

        if (next != null) return next;

        // If no more episodes in current season, try first episode of next season
        next = Video.<Video>find("seriesTitle = ?1 AND seasonNumber > ?2 AND (folder is null or folder = '') AND isActive = true AND (contentType is null or contentType = 'episode')",
                Sort.by("seasonNumber", Sort.Direction.Ascending).and("episodeNumber", Sort.Direction.Ascending),
                current.seriesTitle, current.seasonNumber).firstResult();

        return next;
    }

    @Transactional
    public Video findPreviousEpisode(Video current) {
        if (current == null || current.seriesTitle == null || !"episode".equalsIgnoreCase(current.type)) {
            return null;
        }

        // Try to find previous episode in same season
        Video prev = Video.<Video>find("seriesTitle = ?1 AND seasonNumber = ?2 AND episodeNumber < ?3 AND (folder is null or folder = '') AND isActive = true AND (contentType is null or contentType = 'episode')",
                Sort.by("episodeNumber", Sort.Direction.Descending),
                current.seriesTitle, current.seasonNumber, current.episodeNumber).firstResult();

        if (prev != null) return prev;

        // If no more episodes in current season, try last episode of previous season
        prev = Video.<Video>find("seriesTitle = ?1 AND seasonNumber < ?2 AND (folder is null or folder = '') AND isActive = true AND (contentType is null or contentType = 'episode')",
                Sort.by("seasonNumber", Sort.Direction.Descending).and("episodeNumber", Sort.Direction.Descending),
                current.seriesTitle, current.seasonNumber).firstResult();

        return prev;
    }
    @Transactional
    public List<Video> findPopular(int limit) {
        return Video.<Video>list("isActive = ?1 AND popularityScore > ?2", Sort.by("popularityScore", Sort.Direction.Descending), true, 0.0)
                .stream()
                .limit(limit)
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> findRecommendedByGenre(String genreSlug, Long userId) {
        List<Video> genreVideos = findByGenre(genreSlug, 1, 20);
        
        // Apply personalization based on user preferences
        List<Video> personalizedVideos = personalizeVideoRecommendations(genreVideos, userId);
        
        return personalizedVideos.stream()
                .limit(10)
                .collect(Collectors.toList());
    }

    // ========== SEARCH AND FILTERING ==========

    @Transactional
    public List<Video> searchVideos(String query, List<String> filters, int page, int limit) {
        StringBuilder whereClause = new StringBuilder("WHERE v.isActive = ?1 AND (");
        List<Object> params = new ArrayList<>();
        params.add(true);

        if (query != null && !query.trim().isEmpty()) {
            whereClause.append("(LOWER(v.title) LIKE LOWER(?1) OR LOWER(v.description) LIKE LOWER(?1) OR LOWER(v.overview) LIKE LOWER(?1))");
            params.add("%" + query.toLowerCase() + "%");
        }

        if (filters != null && !filters.isEmpty()) {
            for (String filter : filters) {
                whereClause.append(" AND ?").append(filters.indexOf(filter) + 2);
                params.add(filter);
            }
        }

        whereClause.append(")");
        String fullQuery = "SELECT DISTINCT v FROM Video v JOIN VideoGenre vg ON v.id = vg.video.id JOIN Genre g ON vg.genre.id = g.id " +
                            whereClause + " ORDER BY v.popularityScore DESC, v.releaseYear DESC";

        TypedQuery<Video> typedQuery = em.createQuery(fullQuery, Video.class);
        for (int i = 0; i < params.size(); i++) {
            typedQuery.setParameter(i + 1, params.get(i));
        }
        return typedQuery
                .setFirstResult((page - 1) * limit)
                .setMaxResults(limit)
                .getResultStream()
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> filterByQuality(String quality, int page, int limit) {
        return Video.<Video>list("quality = ?1 AND isActive = ?2", Sort.by("releaseYear", Sort.Direction.Descending), quality, true)
                .stream()
                .skip((page - 1) * limit)
                .limit(limit)
                .collect(Collectors.toList());
    }

    @Transactional
    public List<Video> filterByYearRange(int startYear, int endYear, int page, int limit) {
        return Video.<Video>list("releaseYear >= ?1 AND releaseYear <= ?2 AND isActive = ?3",
                         Sort.by("popularityScore", Sort.Direction.Descending),
                         startYear, endYear, true)
                .stream()
                .skip((page - 1) * limit)
                .limit(limit)
                .collect(Collectors.toList());
    }
    // ========== SUBTITLE OPERATIONS ==========

    @Transactional
    public List<SubtitleTrack> getSubtitleTracks(Long videoId) {
        Video video = Video.findById(videoId);
        if (video != null && video.subtitleTracks != null) {
            return video.subtitleTracks.stream()
                    .filter(track -> track.isActive)
                    .sorted((a, b) -> Long.compare(b.id, a.id))
                    .collect(Collectors.toList());
        }
        return Collections.emptyList();
    }

    @Transactional
    public void updateSubtitleTracks(Long videoId, List<SubtitleTrack> tracks) {
        Video video = Video.findById(videoId);
        if (video != null) {
            // Find existing manual tracks we want to preserve
            List<SubtitleTrack> manualTracks = (video.subtitleTracks != null) ? 
                    video.subtitleTracks.stream().filter(t -> t.isManual).collect(Collectors.toList()) : 
                    new ArrayList<>();
            
            // Clear existing tracks
            if (video.subtitleTracks != null) {
                video.subtitleTracks.clear();
            } else {
                video.subtitleTracks = new ArrayList<>();
            }
            
            // Re-add manual tracks
            video.subtitleTracks.addAll(manualTracks);
            
            // Add new tracks and set bidirectional relationship
            for (SubtitleTrack track : tracks) {
                // Skip if this path is already covered by a manual track
                if (manualTracks.stream().anyMatch(m -> m.fullPath.equals(track.fullPath))) {
                    continue;
                }
                track.video = video;
                video.subtitleTracks.add(track);
            }
            
            video.dateModified = LocalDateTime.now();
            video.persist();
        }
    }

    /**
     * Merge-safe subtitle track refresh: adds newly discovered tracks while
     * preserving existing rows (id, isDefault, isManual, isAiGenerated,
     * userPreferenceOrder) so per-video user preferences keep pointing at valid
     * tracks. Existing tracks are matched by fullPath (external) or
     * trackIndex+codec (embedded); only missing fields are back-filled. Never
     * deletes or clears the video's track collection.
     */
    @Transactional
    public void mergeSubtitleTracks(Long videoId, List<SubtitleTrack> discovered) {
        Video video = Video.findById(videoId);
        if (video == null) {
            return;
        }

        List<SubtitleTrack> existing = (video.subtitleTracks != null) ? video.subtitleTracks : new ArrayList<>();

        // Nothing to do when there are no tracks at all
        if ((discovered == null || discovered.isEmpty()) && existing.isEmpty()) {
            return;
        }

        if (video.subtitleTracks == null) {
            video.subtitleTracks = new ArrayList<>();
        }

        for (SubtitleTrack track : discovered) {
            if (track == null) {
                continue;
            }
            SubtitleTrack match = findMatchingSubtitleTrack(existing, track);
            if (match != null) {
                // Preserve the existing row; back-fill only missing fields
                mergeMissingFields(match, track);
            } else {
                track.video = video;
                video.subtitleTracks.add(track);
            }
        }

        // Recompute hasSubtitles from the merged collection
        video.hasSubtitles = video.subtitleTracks.stream().anyMatch(t -> t.isActive);
        video.dateModified = LocalDateTime.now();
        video.persist();
    }

    private SubtitleTrack findMatchingSubtitleTrack(List<SubtitleTrack> existing, SubtitleTrack track) {
        for (SubtitleTrack candidate : existing) {
            // External tracks: match by absolute file path
            if (track.fullPath != null && track.fullPath.equals(candidate.fullPath)) {
                return candidate;
            }
            // Embedded tracks: match by stream index + codec
            if (track.isEmbedded && candidate.isEmbedded
                    && Objects.equals(track.trackIndex, candidate.trackIndex)
                    && Objects.equals(track.codec, candidate.codec)) {
                return candidate;
            }
        }
        return null;
    }

    private void mergeMissingFields(SubtitleTrack existing, SubtitleTrack discovered) {
        if (existing.filename == null) existing.filename = discovered.filename;
        if (existing.format == null) existing.format = discovered.format;
        if (existing.encoding == null) existing.encoding = discovered.encoding;
        if (existing.fileSize == null) existing.fileSize = discovered.fileSize;
        if (existing.languageCode == null) existing.languageCode = discovered.languageCode;
        if (existing.languageName == null) existing.languageName = discovered.languageName;
        if (existing.displayName == null) existing.displayName = discovered.displayName;
        if (existing.codec == null) existing.codec = discovered.codec;
        if (existing.trackIndex == null) existing.trackIndex = discovered.trackIndex;
        if (existing.isAiGenerated == null) existing.isAiGenerated = discovered.isAiGenerated;
    }

    @Transactional
    public void updateAudioTracks(Long videoId, List<Models.Video.AudioTrack> tracks) {
        Video video = Video.findById(videoId);
        if (video != null) {
            // Clear existing audio tracks
            if (video.audioTracks != null) {
                video.audioTracks.clear();
            } else {
                video.audioTracks = new ArrayList<>();
            }

            // Add new tracks
            if (tracks != null) {
                for (Models.Video.AudioTrack track : tracks) {
                    track.video = video;
                    video.audioTracks.add(track);
                }
            }
            
            // Mark if video has multiple audio tracks
            video.hasMultipleAudioTrack = (tracks != null && tracks.size() > 1);
            
            video.dateModified = LocalDateTime.now();
            video.persist();
        }
    }
    
    // ========== AUDIO TRACKS & PLAYBACK PROGRESS (migrated from VideoAPI) ==========

    // Negative cache for corrupt/unreadable files: videoId -> millis until which
    // we skip re-probing (empty extraction strongly suggests the file is bad).
    private static final long AUDIO_TRACK_PROBE_FAILURE_TTL_MS = 10 * 60_000L;
    private final java.util.Map<Long, Long> audioTrackProbeFailures = new java.util.concurrent.ConcurrentHashMap<>();

    @Transactional
    public List<AudioTrack> getAudioTracks(Long videoId) {
        Video video = Video.findById(videoId);
        if (video == null) {
            return null;
        }
        List<AudioTrack> tracks = AudioTrack.list("video.id", videoId);
        if (tracks != null && !tracks.isEmpty()) {
            return tracks;
        }

        // Lazy on-demand extraction: videos scanned before the audio-track feature
        // existed have no persisted tracks. Probe once and persist so the language
        // toggle appears without a manual re-scan.
        Long skipUntil = audioTrackProbeFailures.get(videoId);
        if (skipUntil != null && System.currentTimeMillis() < skipUntil) {
            return new ArrayList<>();
        }

        List<AudioTrack> extracted = mediaAnalysisService.extractAndPersistAudioTracks(video);
        if (extracted == null || extracted.isEmpty()) {
            // Unreadable/corrupt file or genuinely no audio streams: don't hammer
            // ffprobe on every render/stream request within the TTL window.
            audioTrackProbeFailures.put(videoId, System.currentTimeMillis() + AUDIO_TRACK_PROBE_FAILURE_TTL_MS);
            return new ArrayList<>();
        }
        audioTrackProbeFailures.remove(videoId);
        return extracted;
    }

    // ========== CINEMA HOME (migrated from VideoUiApi.getCinemaHomeFragment) ==========

    /**
     * Owns the ENTIRE cinema-home data workflow inside ONE transaction: the direct
     * Panache queries, continue-watching items, seriesMap dedupe, series enrichment,
     * seriesCache proxy reads, v.genres / series.genres genre maps, and hero-item
     * building. Returns fully-initialized detached data (plain maps + entities whose
     * scalar columns are all loaded) so the API can do lazy-safe HTML assembly only.
     */
    @Transactional
    public CinemaHomeData getCinemaHomeData() {
        // Targeted paginated queries
        List<Video> movies = Video.find("isActive = ?1 and type = ?2 order by dateAdded desc", true, "movie")
            .range(0, 99).list();
        List<Video> episodes = Video.find("isActive = ?1 and type = ?2 and seriesTitle is not null and (contentType is null or contentType = 'episode') order by dateAdded desc", true, "episode")
            .list();

        // --- Continue Watching ---
        List<Video> cwItems = new ArrayList<>();
        java.util.Set<String> seenCW = new java.util.HashSet<>();
        List<VideoState> inProgress = videoStateService.getInProgressVideos();
        for (VideoState vs : inProgress) {
            if (vs.video != null && vs.video.isActive) {
                String key = "cw:" + vs.video.id;
                if (seenCW.add(key)) {
                    // Attach progress data
                    vs.video.watchProgress = vs.watchProgress;
                    if (vs.watchProgress != null) {
                        vs.video.watchProgressPercent = (int) (vs.watchProgress * 100);
                    }
                    cwItems.add(vs.video);
                }
                if (cwItems.size() >= 10) break;
            }
        }

        // --- TV Shows (deduped by seriesTitle, one card per show) ---
        Map<String, Video> seriesMap = new LinkedHashMap<>();
        for (Video v : episodes) {
            String key = v.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
            Video existing = seriesMap.get(key);
            if (existing == null || (v.dateAdded != null && existing.dateAdded != null && v.dateAdded.isAfter(existing.dateAdded))) {
                seriesMap.put(key, v);
            }
        }
        List<Video> tvShows = new ArrayList<>(seriesMap.values());
        if (tvShows.size() > 20) tvShows = tvShows.subList(0, 20);

        // --- Cache and enrich Series entities for TV shows ---
        Map<String, Models.Video.Series> seriesCache = new HashMap<>();
        for (Video v : tvShows) {
            try {
                String seriesTitle = v.seriesTitle;
                if (seriesTitle == null || seriesTitle.isBlank()) continue;
                String cacheKey = seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
                if (seriesCache.containsKey(cacheKey)) continue;
                Models.Video.Series series = v.series;
                if (series == null) {
                    series = Models.Video.Series.find("title", seriesTitle).firstResult();
                }
                if (series != null && series.id != null) {
                    videoMetadataService.enrichSeriesTextMetadataAsync(series.id);
                    seriesCache.put(cacheKey, series);
                }
            } catch (Exception e) {
                LOGGER.debug("Could not enrich series for '{}': {}", v.seriesTitle, e.getMessage());
            }
        }

        // Bulk-load every Series once so per-card rendering never queries the DB (N+1)
        Map<String, Models.Video.Series> allSeriesByTitle = new HashMap<>();
        for (Models.Video.Series s : Models.Video.Series.<Models.Video.Series>listAll()) {
            if (s.title == null || s.title.isBlank()) continue;
            String sKey = s.title.toLowerCase().replaceAll("[^a-z0-9]", "");
            if (!sKey.isEmpty()) allSeriesByTitle.putIfAbsent(sKey, s);
        }

        // --- Trending: dedup by seriesTitle, sorted by rating ---
        Map<String, Video> trendingMap = new LinkedHashMap<>();
        List<Video> allCombined = new ArrayList<>();
        allCombined.addAll(movies);
        allCombined.addAll(episodes);
        for (Video v : allCombined) {
            double rating = 0.0;
            if (v.imdbRating != null) rating = v.imdbRating;
            else if (v.tmdbRating != null) rating = v.tmdbRating;
            else if ("episode".equalsIgnoreCase(v.type) && v.seriesTitle != null) {
                try {
                    String trendingKey = v.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
                    Models.Video.Series series = allSeriesByTitle.get(trendingKey);
                    if (series != null) {
                        rating = series.tmdbRating != null ? series.tmdbRating : (series.imdbRating != null ? series.imdbRating : 0.0);
                    }
                } catch (Exception e) {
                    // Fall through with 0.0 rating
                }
            }
            String key = (v.seriesTitle != null ? v.seriesTitle : v.title != null ? v.title : "").toLowerCase().replaceAll("[^a-z0-9]", "");
            if (key.isEmpty()) continue;
            Video existing = trendingMap.get(key);
            double existingRating = existing != null ? (existing.imdbRating != null ? existing.imdbRating : (existing.tmdbRating != null ? existing.tmdbRating : 0.0)) : 0.0;
            if (existingRating <= 0 && existing != null && "episode".equalsIgnoreCase(existing.type) && existing.seriesTitle != null) {
                try {
                    String exKey = existing.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
                    Models.Video.Series exSeries = allSeriesByTitle.get(exKey);
                    if (exSeries != null) {
                        existingRating = exSeries.tmdbRating != null ? exSeries.tmdbRating : (exSeries.imdbRating != null ? exSeries.imdbRating : 0.0);
                    }
                } catch (Exception e) {}
            }
            if (existing == null || rating > existingRating) {
                trendingMap.put(key, v);
            }
        }
        List<Video> trending = new ArrayList<>(trendingMap.values());
        trending.sort((a, b) -> {
            double ra = 0.0, rb = 0.0;
            if (a.imdbRating != null) ra = a.imdbRating;
            else if (a.tmdbRating != null) ra = a.tmdbRating;
            else if ("episode".equalsIgnoreCase(a.type) && a.seriesTitle != null) {
                String k = a.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
                Models.Video.Series s = seriesCache.get(k);
                if (s != null) ra = s.tmdbRating != null ? s.tmdbRating : (s.imdbRating != null ? s.imdbRating : 0.0);
            }
            if (b.imdbRating != null) rb = b.imdbRating;
            else if (b.tmdbRating != null) rb = b.tmdbRating;
            else if ("episode".equalsIgnoreCase(b.type) && b.seriesTitle != null) {
                String k = b.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
                Models.Video.Series s = seriesCache.get(k);
                if (s != null) rb = s.tmdbRating != null ? s.tmdbRating : (s.imdbRating != null ? s.imdbRating : 0.0);
            }
            return Double.compare(rb, ra);
        });
        if (trending.size() > 20) trending = trending.subList(0, 20);

        // --- Recently Updated: episodes sorted by dateAdded, deduped by series ---
        List<Video> recentlyUpdated = episodes.stream()
            .sorted((a, b) -> {
                if (a.dateAdded == null && b.dateAdded == null) return 0;
                if (a.dateAdded == null) return 1;
                if (b.dateAdded == null) return -1;
                return b.dateAdded.compareTo(a.dateAdded);
            })
            .collect(Collectors.toList());
        // Dedupe by seriesTitle
        Set<String> seenSeries = new HashSet<>();
        List<Video> dedupedUpdates = new ArrayList<>();
        for (Video v : recentlyUpdated) {
            String key = v.seriesTitle != null ? v.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "") : String.valueOf(v.id);
            if (seenSeries.add(key)) {
                dedupedUpdates.add(v);
            }
        }
        if (dedupedUpdates.size() > 20) dedupedUpdates = dedupedUpdates.subList(0, 20);

        // --- Recently Added Movies (sorted by dateAdded) ---
        List<Video> recentlyAddedMovies = movies.stream()
            .sorted((a, b) -> {
                if (a.dateAdded == null && b.dateAdded == null) return 0;
                if (a.dateAdded == null) return 1;
                if (b.dateAdded == null) return -1;
                return b.dateAdded.compareTo(a.dateAdded);
            })
            .limit(20)
            .collect(Collectors.toList());

        // --- Build movie genre map (deduplicated across genres) ---
        Map<String, List<Video>> movieGenreMap = new LinkedHashMap<>();
        for (Video v : movies) {
            if (v.genres != null) {
                for (String g : v.genres) {
                    if (g != null && !g.equalsIgnoreCase("anime")) {
                        movieGenreMap.computeIfAbsent(g, k -> new ArrayList<>()).add(v);
                    }
                }
            }
        }
        // Filter genres with >= 2 movies, sort by count desc
        List<Map.Entry<String, List<Video>>> movieGenreEntries = new ArrayList<>(movieGenreMap.entrySet());
        movieGenreEntries.removeIf(e -> e.getValue().size() < 2);
        movieGenreEntries.sort((a, b) -> Integer.compare(b.getValue().size(), a.getValue().size()));
        // Deduplicate: each video appears only in the first (largest) genre row it matches
        Set<Long> movieIdsInGenres = new HashSet<>();
        for (Map.Entry<String, List<Video>> entry : movieGenreEntries) {
            List<Video> deduped = new ArrayList<>();
            for (Video v : entry.getValue()) {
                if (v.id != null && movieIdsInGenres.add(v.id)) {
                    deduped.add(v);
                }
            }
            entry.setValue(deduped);
        }
        movieGenreEntries.removeIf(e -> e.getValue().size() < 2);

        // --- Recently Added TV Shows (deduped, sorted by dateAdded) ---
        List<Video> recentlyAddedShows = new ArrayList<>(seriesMap.values());
        recentlyAddedShows.sort((a, b) -> {
            if (a.dateAdded == null && b.dateAdded == null) return 0;
            if (a.dateAdded == null) return 1;
            if (b.dateAdded == null) return -1;
            return b.dateAdded.compareTo(a.dateAdded);
        });
        if (recentlyAddedShows.size() > 20) recentlyAddedShows = recentlyAddedShows.subList(0, 20);

        // --- Build TV show genre map (deduplicated across genres) ---
        Map<String, List<Video>> tvGenreMap = new LinkedHashMap<>();
        for (Video v : tvShows) {
            String cacheKey = v.seriesTitle != null ? v.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "") : null;
            Models.Video.Series series = cacheKey != null ? seriesCache.get(cacheKey) : null;
            List<String> genres = (series != null && series.genres != null && !series.genres.isEmpty())
                ? series.genres
                : ((v.series != null && v.series.genres != null && !v.series.genres.isEmpty())
                    ? v.series.genres
                    : v.genres);
            if (genres != null) {
                for (String g : genres) {
                    if (g != null && !g.equalsIgnoreCase("anime")) {
                        tvGenreMap.computeIfAbsent(g, k -> new ArrayList<>()).add(v);
                    }
                }
            }
        }
        List<Map.Entry<String, List<Video>>> tvGenreEntries = new ArrayList<>(tvGenreMap.entrySet());
        tvGenreEntries.sort((a, b) -> Integer.compare(b.getValue().size(), a.getValue().size()));
        // Deduplicate: each show appears only in the first (largest) genre row it matches
        Set<Long> tvIdsInGenres = new HashSet<>();
        for (Map.Entry<String, List<Video>> entry : tvGenreEntries) {
            List<Video> deduped = new ArrayList<>();
            for (Video v : entry.getValue()) {
                if (v.id != null && tvIdsInGenres.add(v.id)) {
                    deduped.add(v);
                }
            }
            entry.setValue(deduped);
        }

        // --- Hero items: tiered selection ---
        List<Map<String, Object>> heroItemsList = new ArrayList<>();

        // Tier 1: Most recently watched from continue-watching
        if (!cwItems.isEmpty()) {
            for (Video v : cwItems.subList(0, Math.min(5, cwItems.size()))) {
                heroItemsList.add(buildCinemaHeroItem(v));
            }
        }

        // Tier 2: Highest-rated movie with description
        if (heroItemsList.isEmpty()) {
            movies.stream()
                .filter(v -> v.description != null && !v.description.isBlank())
                .sorted((a, b) -> {
                    double ra = a.imdbRating != null ? a.imdbRating : (a.tmdbRating != null ? a.tmdbRating : 0.0);
                    double rb = b.imdbRating != null ? b.imdbRating : (b.tmdbRating != null ? b.tmdbRating : 0.0);
                    return Double.compare(rb, ra);
                })
                .filter(v -> (v.imdbRating != null ? v.imdbRating : (v.tmdbRating != null ? v.tmdbRating : 0.0)) > 0)
                .limit(5)
                .forEach(v -> heroItemsList.add(buildCinemaHeroItem(v)));
        }

        // Tier 3: Most recently added movie
        if (heroItemsList.isEmpty()) {
            movies.stream()
                .sorted((a, b) -> {
                    if (a.dateAdded == null && b.dateAdded == null) return 0;
                    if (a.dateAdded == null) return 1;
                    if (b.dateAdded == null) return -1;
                    return b.dateAdded.compareTo(a.dateAdded);
                })
                .limit(5)
                .forEach(v -> heroItemsList.add(buildCinemaHeroItem(v)));
        }

        return new CinemaHomeData(movies, episodes, tvShows, allSeriesByTitle, trending,
            dedupedUpdates, recentlyAddedMovies, movieGenreEntries, recentlyAddedShows,
            tvGenreEntries, heroItemsList);
    }

    /**
     * Fully-initialized detached cinema-home data. Entity lists are loaded inside the
     * transaction with all scalar columns; the API must only read scalar fields and
     * plain maps — never trigger lazy loading on Video.series / Series.* / genres.
     */
    public static class CinemaHomeData {
        public final List<Video> movies;
        public final List<Video> episodes;
        public final List<Video> tvShows;
        public final Map<String, Models.Video.Series> allSeriesByTitle;
        public final List<Video> trending;
        public final List<Video> recentlyUpdated;
        public final List<Video> recentlyAddedMovies;
        public final List<Map.Entry<String, List<Video>>> movieGenreEntries;
        public final List<Video> recentlyAddedShows;
        public final List<Map.Entry<String, List<Video>>> tvGenreEntries;
        public final List<Map<String, Object>> heroItemsList;

        public CinemaHomeData(List<Video> movies, List<Video> episodes, List<Video> tvShows,
                              Map<String, Models.Video.Series> allSeriesByTitle, List<Video> trending,
                              List<Video> recentlyUpdated, List<Video> recentlyAddedMovies,
                              List<Map.Entry<String, List<Video>>> movieGenreEntries,
                              List<Video> recentlyAddedShows,
                              List<Map.Entry<String, List<Video>>> tvGenreEntries,
                              List<Map<String, Object>> heroItemsList) {
            this.movies = movies;
            this.episodes = episodes;
            this.tvShows = tvShows;
            this.allSeriesByTitle = allSeriesByTitle;
            this.trending = trending;
            this.recentlyUpdated = recentlyUpdated;
            this.recentlyAddedMovies = recentlyAddedMovies;
            this.movieGenreEntries = movieGenreEntries;
            this.recentlyAddedShows = recentlyAddedShows;
            this.tvGenreEntries = tvGenreEntries;
            this.heroItemsList = heroItemsList;
        }
    }

    /**
     * Builds hero item data map with pre-computed URLs (avoids lazy-loading series).
     * Must run inside getCinemaHomeData()'s transaction.
     */
    private Map<String, Object> buildCinemaHeroItem(Video v) {
        Map<String, Object> item = new LinkedHashMap<>();
        item.put("id", v.id);
        item.put("type", v.type != null ? v.type : "movie");
        item.put("title", v.title != null ? v.title : (v.seriesTitle != null ? v.seriesTitle : ""));
        item.put("seriesTitle", v.seriesTitle);
        // Episodes show the series synopsis in the hero: per-episode recaps can be
        // very long, while the hero is a showcase for the whole title.
        String description = v.description != null ? v.description : (v.overview != null ? v.overview : "");
        if ("episode".equalsIgnoreCase(v.type) && v.seriesTitle != null) {
            String synopsis = resolveCinemaSeriesSynopsis(v);
            if (!synopsis.isBlank()) {
                description = synopsis;
            }
        }
        item.put("description", description);
        item.put("overview", v.overview);
        // Episodes carry no rating/year of their own (fields default to 0.0) —
        // fall back to the series values so TV shows still show rating and year.
        Double imdbRating = v.imdbRating != null && v.imdbRating > 0 ? v.imdbRating : null;
        Double tmdbRating = v.tmdbRating != null && v.tmdbRating > 0 ? v.tmdbRating : null;
        Integer releaseYear = v.releaseYear;
        if ("episode".equalsIgnoreCase(v.type)) {
            Models.Video.Series series = resolveCinemaSeries(v);
            if (series != null) {
                if (imdbRating == null && series.imdbRating != null && series.imdbRating > 0) {
                    imdbRating = series.imdbRating;
                }
                if (tmdbRating == null && series.tmdbRating != null && series.tmdbRating > 0) {
                    tmdbRating = series.tmdbRating;
                }
                if (releaseYear == null && series.releaseYear != null) {
                    releaseYear = series.releaseYear;
                }
            }
        }
        item.put("imdbRating", imdbRating);
        item.put("tmdbRating", tmdbRating);
        item.put("releaseYear", releaseYear);
        item.put("duration", v.duration != null ? v.duration : 0L);
        item.put("favorite", v.favorite);
        item.put("watchProgressPercent", v.watchProgressPercent != null ? v.watchProgressPercent : 0);
        return item;
    }

    /**
     * Returns the series synopsis for an episode, or "" when unavailable.
     * Looks up the Series via the video's relationship first, then by title.
     */
    private String resolveCinemaSeriesSynopsis(Video v) {
        Models.Video.Series series = resolveCinemaSeries(v);
        if (series != null) {
            String synopsis = series.description != null ? series.description : series.overview;
            if (synopsis != null && !synopsis.isBlank()) {
                return synopsis;
            }
        }
        return "";
    }

    /**
     * Resolves the Series entity for an episode, or null when unavailable.
     * Looks up the Series via the video's relationship first, then by title.
     */
    private Models.Video.Series resolveCinemaSeries(Video v) {
        if (v == null || !"episode".equalsIgnoreCase(v.type) || v.seriesTitle == null || v.seriesTitle.isBlank()) {
            return null;
        }
        try {
            Models.Video.Series series = v.series;
            if (series == null) {
                series = Models.Video.Series.find("title", v.seriesTitle).firstResult();
            }
            return series;
        } catch (Exception e) {
            LOGGER.debug("Could not load series for '{}': {}", v.seriesTitle, e.getMessage());
            return null;
        }
    }

    // ========== PLAYBACK FRAGMENT (migrated from VideoUiApi.getPlaybackFragment) ==========

    /**
     * Per-profile resume position for a video (VideoState.currentTime with a
     * watchProgress fallback and a >=95%-watched reset). Single source of truth
     * shared by the playback fragment (getPlaybackData), the metadata endpoint
     * (VideoAPI.getVideoMetadata) and the session controller
     * (VideoController.selectVideo), so every playback path — initial load,
     * local select and WS/remote swap — agrees on where to resume.
     */
    @Transactional
    public double getResumeTime(Video item) {
        return getResumeTime(item, null);
    }

    /**
     * Per-profile resume time. When {@code profileId} is null this falls back to the
     * account's active profile, which is what every legacy caller gets.
     */
    @Transactional
    public double getResumeTime(Video item, Long profileId) {
        if (item == null) return 0;
        double resumeTime = 0;
        try {
            VideoState progress = videoStateService.getOrCreate(item, profileId);
            if (progress != null && progress.currentTime > 0) {
                resumeTime = progress.currentTime;
            } else if (progress != null && progress.watchProgress != null && progress.watchProgress > 0 && progress.watchProgress < 0.95) {
                resumeTime = progress.watchProgress * item.getDurationSeconds();
            }
            if (resumeTime > 0 && item.getDurationSeconds() > 0 && (resumeTime / item.getDurationSeconds()) >= 0.95) {
                resumeTime = 0.0;
            }
        } catch (Exception e) {
            LOGGER.warn("Could not load resumeTime for video {}: {}", item.id, e.getMessage());
        }
        return resumeTime;
    }

    /**
     * Owns the ENTIRE playback-fragment data workflow inside ONE transaction: the
     * Video find + lazy-collection init, per-profile playback-state resume
     * computation, next/prev episode resolution, the web-transcode decision,
     * settings (auto-skip + default player), the full info section (item.series
     * lazy read + Series ElementCollections genres/cast/directors/writers/networks),
     * and the collection / episodes / trending carousel items (entry.video /
     * entry.externalVideo lazy reads). Returns fully-initialized detached data —
     * scalar flags, plain maps of scalars, and a Video whose lazy collections were
     * initialized by find() — so the API can do lazy-safe Qute rendering only.
     */
    @Transactional
    public PlaybackData getPlaybackData(Long videoId, Long collectionId, String userAgent) {
        return getPlaybackData(videoId, collectionId, userAgent, null);
    }

    @Transactional
    public PlaybackData getPlaybackData(Long videoId, Long collectionId, String userAgent, Long profileId) {
        Video item = find(videoId);
        if (item == null) return null;

        boolean hlsStreaming = false;
        if (profileId != null) {
            Models.Settings.Profile profile = Models.Settings.Profile.findById(profileId);
            if (profile != null) hlsStreaming = profile.hlsStreaming;
        }

        // Audio auto-selection: when no saved per-video preference exists, apply the fallback order
        // (preferred-language stereo -> same-language any-channels -> container default -> first audible).
        // Saved preference (defaultAudioTrackId) keeps absolute priority.
        ensureEffectiveAudioPreference(item);

        // Per-profile resume time from VideoState (single source: getResumeTime).
        // The fragment's caller passes its profile; without it every device under
        // one account resumed from whichever profile was last active server-side.
        double resumeTime = getResumeTime(item, profileId);

        Video nextEpisode = findNextEpisode(item);
        Video prevEpisode = findPreviousEpisode(item);

        boolean isMKV = item.path != null && item.path.toLowerCase().endsWith(".mkv");
        boolean needsTranscoding = isMKV || transcodingService.isTranscodeNeededForWeb(item, userAgent);
        // TEMPORARY PATH: the automatic in-place conversion gate is disabled.
        // Files whose codec the browser cannot play are now streamed via the
        // on-the-fly remux/transcode path (VideoAPI.streamVideo →
        // TranscodingService), which converts the codec live (video → H.264,
        // audio → AAC) and caches the result in the temp dir. The source file
        // is never overwritten. To restore the old behavior, set needsConversion
        // to isTranscodeNeededForWeb(...) and re-add the startConversion block.
        boolean needsConversion = false;
        String conversionJobId = null;
        String conversionStatus = null;

        // Load settings (auto-skip + default player)
        Models.Settings.Settings settings = settingsService.getOrCreateSettings();
        boolean autoSkipIntro = settings.getAutoSkipIntro();
        boolean autoSkipRecap = settings.getAutoSkipRecap();
        boolean autoSkipOutro = settings.getAutoSkipOutro();
        String defaultPlayer = settings.getDefaultPlayer();

        List<Map<String, Object>> carouselItems = new ArrayList<>();
        int currentCarouselIndex = 0;
        String carouselTitle = "";
        String collectionName = null;
        Map<String, Object> infoSection = new LinkedHashMap<>();

        buildInfoSection(infoSection, item);

        if (collectionId != null) {
            Models.Video.MediaCollection coll = collectionService.getCollection(collectionId);
            if (coll != null) {
                collectionName = coll.name;
                carouselTitle = coll.name;
                List<Models.Video.CollectionEntry> entries = collectionService.getEntries(collectionId);
                int idx = 0;
                for (Models.Video.CollectionEntry entry : entries) {
                    Map<String, Object> ci = new LinkedHashMap<>();
                    if (entry.video != null) {
                        ci.put("id", entry.video.id);
                        ci.put("title", entry.video.title != null ? entry.video.title : "");
                        ci.put("seriesTitle", entry.video.seriesTitle != null ? entry.video.seriesTitle : "");
                        ci.put("seasonNumber", entry.video.seasonNumber != null ? entry.video.seasonNumber : 0);
                        ci.put("episodeNumber", entry.video.episodeNumber != null ? entry.video.episodeNumber : 0);
                        ci.put("type", entry.video.type != null ? entry.video.type : "");
                        ci.put("mediaType", "video");
                        ci.put("thumbnailPath", entry.video.thumbnailPath);
                        boolean isCurrent = entry.video.id.equals(videoId);
                        ci.put("isCurrent", isCurrent);
                        if (isCurrent) currentCarouselIndex = idx;
                    } else if (entry.externalVideo != null) {
                        ci.put("id", entry.externalVideo.id);
                        ci.put("title", entry.externalVideo.title != null ? entry.externalVideo.title : "");
                        ci.put("seriesTitle", entry.externalVideo.seriesTitle != null ? entry.externalVideo.seriesTitle : "");
                        ci.put("seasonNumber", entry.externalVideo.seasonNumber != null ? entry.externalVideo.seasonNumber : 0);
                        ci.put("episodeNumber", entry.externalVideo.episodeNumber != null ? entry.externalVideo.episodeNumber : 0);
                        ci.put("type", entry.externalVideo.entryType == Models.ExistingVideo.EPISODE ? "Episode" : "");
                        ci.put("mediaType", "external");
                        ci.put("thumbnailPath", null);
                        ci.put("isCurrent", false);
                    }
                    ci.put("entryId", entry.id);
                    ci.put("collectionId", collectionId);
                    carouselItems.add(ci);
                    idx++;
                }
            }
        } else {
            String videoType = item.type != null ? item.type.toLowerCase() : "";
            if (videoType.contains("episode") && item.seriesTitle != null && !item.seriesTitle.isBlank()) {
                carouselTitle = "Episodes — " + item.seriesTitle;
                List<Video> episodes = findEpisodesForSeries(item.seriesTitle);
                int idx = 0;
                for (Video ep : episodes) {
                    Map<String, Object> ci = new LinkedHashMap<>();
                    ci.put("id", ep.id);
                    ci.put("title", ep.title != null ? ep.title : "");
                    ci.put("seriesTitle", ep.seriesTitle != null ? ep.seriesTitle : "");
                    ci.put("seasonNumber", ep.seasonNumber != null ? ep.seasonNumber : 0);
                    ci.put("episodeNumber", ep.episodeNumber != null ? ep.episodeNumber : 0);
                    ci.put("type", ep.type != null ? ep.type : "");
                    ci.put("mediaType", "video");
                    ci.put("thumbnailPath", ep.thumbnailPath);
                    boolean isCurrent = ep.id.equals(videoId);
                    ci.put("isCurrent", isCurrent);
                    if (isCurrent) currentCarouselIndex = idx;
                    ci.put("entryId", null);
                    ci.put("collectionId", null);
                    carouselItems.add(ci);
                    idx++;
                }
            } else {
                carouselTitle = "Recommended";
                List<Video> trending = findTrending(20);
                int idx = 0;
                for (Video v : trending) {
                    Map<String, Object> ci = new LinkedHashMap<>();
                    ci.put("id", v.id);
                    ci.put("title", v.title != null ? v.title : "");
                    ci.put("seriesTitle", v.seriesTitle != null ? v.seriesTitle : "");
                    ci.put("seasonNumber", v.seasonNumber != null ? v.seasonNumber : 0);
                    ci.put("episodeNumber", v.episodeNumber != null ? v.episodeNumber : 0);
                    ci.put("type", v.type != null ? v.type : "");
                    ci.put("mediaType", "video");
                    ci.put("thumbnailPath", v.thumbnailPath);
                    boolean isCurrent = v.id.equals(videoId);
                    ci.put("isCurrent", isCurrent);
                    if (isCurrent) currentCarouselIndex = idx;
                    ci.put("entryId", null);
                    ci.put("collectionId", null);
                    carouselItems.add(ci);
                    idx++;
                }
            }
        }

        boolean hasCarousel = !carouselItems.isEmpty();

        return new PlaybackData(item, resumeTime, needsTranscoding, needsConversion,
            conversionJobId, conversionStatus,
            nextEpisode != null ? nextEpisode.id : null,
            prevEpisode != null ? prevEpisode.id : null,
            autoSkipIntro, autoSkipRecap, autoSkipOutro, defaultPlayer,
            carouselItems, currentCarouselIndex, carouselTitle, hasCarousel, collectionId, collectionName, infoSection,
            hlsStreaming);
    }

    /**
     * Builds the info-section payload for the playback fragment. Reads the lazy
     * item.series relationship and the Series ElementCollections (genres/cast/
     * directors/writers/networks) while the persistence context is still open and
     * stores only scalars / lists of strings in the map so nothing lazy escapes.
     * Must run inside getPlaybackData()'s transaction.
     */
    private void buildInfoSection(Map<String, Object> info, Video item) {
        info.put("infoType", item.type != null && item.type.equalsIgnoreCase("episode") ? "episode" : "movie");
        info.put("title", item.title != null ? item.title : "");
        info.put("seriesTitle", item.seriesTitle != null ? item.seriesTitle : "");
        info.put("seasonNumber", item.seasonNumber != null ? item.seasonNumber : 0);
        info.put("episodeNumber", item.episodeNumber != null ? item.episodeNumber : 0);
        info.put("episodeTitle", item.episodeTitle != null ? item.episodeTitle : "");
        info.put("releaseYear", item.releaseYear);
        info.put("runtimeMins", item.runtimeMins);

        boolean isEpisode = item.series != null && "episode".equalsIgnoreCase(item.type);
        Models.Video.Series s = isEpisode ? item.series : null;

        info.put("mpaaRating", (s != null && s.mpaaRating != null) ? s.mpaaRating : item.mpaaRating != null ? item.mpaaRating : "");
        info.put("overview", (s != null && s.overview != null && !s.overview.isBlank()) ? s.overview
            : (item.overview != null ? item.overview : (item.description != null ? item.description : "")));
        info.put("tagline", (s != null && s.tagline != null && !s.tagline.isBlank()) ? s.tagline
            : (item.tagline != null ? item.tagline : ""));
        info.put("genres", (s != null && s.genres != null && !s.genres.isEmpty())
            ? s.genres : item.genres);
        info.put("imdbRating", (s != null && s.imdbRating != null) ? s.imdbRating : item.imdbRating);
        info.put("tmdbRating", (s != null && s.tmdbRating != null) ? s.tmdbRating : item.tmdbRating);
        info.put("metacriticRating", (s != null && s.metacriticRating != null) ? s.metacriticRating : (item.metacriticRating != null ? item.metacriticRating : null));
        info.put("cast", (s != null && s.cast != null && !s.cast.isEmpty()) ? s.cast : item.cast);
        info.put("directors", (s != null && s.directors != null && !s.directors.isEmpty()) ? s.directors : item.directors);
        info.put("writers", (s != null && s.writers != null && !s.writers.isEmpty()) ? s.writers : item.writers);
        info.put("productionCompanies", item.productionCompanies);
        info.put("awards", item.awards != null ? item.awards : "");
        info.put("budget", item.budget);
        info.put("revenue", item.revenue);
        info.put("originalLanguage", (s != null && s.originalLanguage != null) ? s.originalLanguage : (item.originalLanguage != null ? item.originalLanguage : ""));
        info.put("productionCountries", item.productionCountries != null ? item.productionCountries : "");
        info.put("releaseDate", item.releaseDate != null ? item.releaseDate : "");
        info.put("trailerUrl", item.trailerUrl != null ? item.trailerUrl : "");
        info.put("parentsGuide", item.parentsGuide != null ? item.parentsGuide : "");
        info.put("collectionName", item.collectionName != null ? item.collectionName : "");
        info.put("franchiseName", item.franchiseName != null ? item.franchiseName : "");
        info.put("resolution", item.resolution != null ? item.resolution : "");
        info.put("displayResolution", item.displayResolution != null ? item.displayResolution : "");
        info.put("videoCodec", item.videoCodec != null ? item.videoCodec : "");
        info.put("audioChannels", item.audioChannels);
        info.put("status", (s != null && s.status != null) ? s.status : (item.status != null ? item.status : ""));
        info.put("networks", (s != null && s.networks != null && !s.networks.isEmpty()) ? s.networks : item.networks);
    }

    /**
     * Fully-initialized detached playback-fragment data. The Video was loaded by
     * find() inside the transaction (all its lazy collections initialized) and only
     * scalar columns are read afterwards; infoSection and carouselItems are plain
     * maps of scalars. Never touch item.series / Series ElementCollections outside
     * the transaction — those are fully consumed by buildInfoSection() already.
     */
    public static class PlaybackData {
        public final Video item;
        public final double resumeTime;
        public final boolean needsTranscoding;
        public final boolean needsConversion;
        public final String conversionJobId;
        public final String conversionStatus;
        public final Long nextEpisodeId;
        public final Long prevEpisodeId;
        public final boolean autoSkipIntro;
        public final boolean autoSkipRecap;
        public final boolean autoSkipOutro;
        public final String defaultPlayer;
        public final List<Map<String, Object>> carouselItems;
        public final int currentCarouselIndex;
        public final String carouselTitle;
        public final boolean hasCarousel;
        public final Long collectionId;
        public final String collectionName;
        public final Map<String, Object> infoSection;
        public final boolean hlsStreaming;

        public PlaybackData(Video item, double resumeTime, boolean needsTranscoding, boolean needsConversion,
                            String conversionJobId, String conversionStatus, Long nextEpisodeId, Long prevEpisodeId,
                            boolean autoSkipIntro, boolean autoSkipRecap, boolean autoSkipOutro, String defaultPlayer,
                            List<Map<String, Object>> carouselItems, int currentCarouselIndex, String carouselTitle,
                            boolean hasCarousel, Long collectionId, String collectionName,
                            Map<String, Object> infoSection, boolean hlsStreaming) {
            this.item = item;
            this.resumeTime = resumeTime;
            this.needsTranscoding = needsTranscoding;
            this.needsConversion = needsConversion;
            this.conversionJobId = conversionJobId;
            this.conversionStatus = conversionStatus;
            this.nextEpisodeId = nextEpisodeId;
            this.prevEpisodeId = prevEpisodeId;
            this.autoSkipIntro = autoSkipIntro;
            this.autoSkipRecap = autoSkipRecap;
            this.autoSkipOutro = autoSkipOutro;
            this.defaultPlayer = defaultPlayer;
            this.carouselItems = carouselItems;
            this.currentCarouselIndex = currentCarouselIndex;
            this.carouselTitle = carouselTitle;
            this.hasCarousel = hasCarousel;
            this.collectionId = collectionId;
            this.collectionName = collectionName;
            this.infoSection = infoSection;
            this.hlsStreaming = hlsStreaming;
        }
    }

    // ========== IMPORT AND CREATION ==========

    @Transactional
    public Video createVideoFromMediaFile(Models.Video.MediaFile mediaFile) {
        Video video = new Video();
        
        // Core identification
        video.path = mediaFile.path;
        video.filename = VideoTypeDetection.extractFilenameFromPath(mediaFile.path);
        video.type = VideoTypeDetection.detectVideoType(mediaFile);
        
        // Technical metadata
        video.resolution = mediaFile.width + "x" + mediaFile.height;
        video.displayResolution = VideoTypeDetection.calculateDisplayResolution(video.resolution);
        video.videoCodec = mediaFile.videoCodec;
        video.audioCodec = mediaFile.audioCodec;
        video.duration = mediaFile.durationSeconds * 1000L; // Convert to milliseconds
        video.size = mediaFile.size;
        video.lastModified = mediaFile.lastModified;
        video.quality = VideoTypeDetection.detectQuality(mediaFile);
        video.hasSubtitles = mediaFile.hasEmbeddedSubtitles;
        video.releaseGroup = mediaFile.releaseGroup;
        video.source = mediaFile.source;
        
        // Discover and associate subtitle tracks
        List<SubtitleTrack> subtitleTracks = subtitleMatcher.discoverSubtitleTracks(
                java.nio.file.Path.of(mediaFile.path), video);
        
        // Set defaults
        if (video.dateAdded == null) {
            video.dateAdded = LocalDateTime.now();
        }
        video.dateModified = LocalDateTime.now();
        
        video.persist();
        updateSubtitleTracks(video.id, subtitleTracks);
        return video;
    }

    @Transactional
    public void updateTitle(Long id, String title) {
        Video video = Video.findById(id);
        if (video != null) {
            video.title = title;
            video.titleManuallyEdited = true; // Mark as manually edited
            video.dateModified = LocalDateTime.now();
            video.persist();
            LOGGER.info("Updated title for video ID {}: '{}'", id, title);
        }
    }

    /**
     * One-off maintenance: strips a leading "[Release-Group]" prefix from stored
     * display titles ("[Judas] Bleach - 257" -> "Bleach - 257"). Older scans
     * produced these because the extras/sub-folder naming branch used the raw
     * file name. New scans strip the prefix at naming time; this repairs rows
     * that are already in the database.
     *
     * <p>Manually edited titles are never touched. A title that consisted only
     * of brackets becomes null so the UI composes it from series/season/episode.
     *
     * @param dryRun when true nothing is written; the report still shows what
     *               would change
     * @param limit  maximum number of rows to inspect in this call
     */
    @Transactional
    public Map<String, Object> cleanLeadingBracketTitles(boolean dryRun, int limit) {
        int pageSize = Math.max(1, Math.min(limit, 5000));
        // Legacy rows can carry NULL in the flag column even though the entity
        // field is a primitive boolean, so "= false" alone silently skips them.
        List<Video> candidates = Video.<Video>find(
                "(title like '[%' or episodeTitle like '[%')"
                        + " and (titleManuallyEdited is null or titleManuallyEdited = false)")
                .page(0, pageSize).list();

        int changed = 0;
        List<Map<String, String>> samples = new ArrayList<>();
        for (Video video : candidates) {
            String newTitle = cleanBracketPrefix(video.title);
            String newEpisodeTitle = cleanBracketPrefix(video.episodeTitle);
            boolean titleChanged = !Objects.equals(newTitle, video.title);
            boolean episodeChanged = !Objects.equals(newEpisodeTitle, video.episodeTitle);
            if (!titleChanged && !episodeChanged) {
                continue;
            }
            changed++;
            if (samples.size() < 10) {
                samples.add(Map.of(
                        "id", String.valueOf(video.id),
                        "before", String.valueOf(video.title),
                        "after", String.valueOf(newTitle)));
            }
            if (!dryRun) {
                if (titleChanged) video.title = newTitle;
                if (episodeChanged) video.episodeTitle = newEpisodeTitle;
                video.dateModified = LocalDateTime.now();
                video.persist();
            }
        }

        LOGGER.info("Bracket title cleanup: scanned={}, changed={}, dryRun={}",
                candidates.size(), changed, dryRun);

        Map<String, Object> result = new LinkedHashMap<>();
        result.put("scanned", candidates.size());
        result.put("changed", changed);
        result.put("dryRun", dryRun);
        result.put("samples", samples);
        return result;
    }

    /** Strips leading release tags, mapping an all-bracket title to null. */
    private static String cleanBracketPrefix(String title) {
        if (title == null) return null;
        String cleaned = SmartNamingService.stripLeadingBracketTags(title);
        if (cleaned.equals(title)) return title;
        return cleaned.isEmpty() ? null : cleaned;
    }

    @Transactional
    public void updateMetadata(Long id, String title, String seriesTitle, String episodeTitle, Integer seasonNumber, Integer episodeNumber, String type, String showImdbId, String imdbId) {
        Video video = Video.findById(id);
        if (video != null) {
            // Mark as manually edited when user explicitly sets these values
            if (title != null) {
                video.title = title;
                video.titleManuallyEdited = true;
            }
            if (seriesTitle != null) {
                video.seriesTitle = seriesTitle;
                video.seriesTitleManuallyEdited = true;
            }
            video.episodeTitle = episodeTitle;
            video.seasonNumber = seasonNumber;
            if (seasonNumber != null) {
                video.seasonManuallyEdited = true;
            }            video.episodeNumber = episodeNumber;
            if (episodeNumber != null) {
                video.episodeManuallyEdited = true;
            }
            video.type = type;
            if (showImdbId != null && !showImdbId.isBlank()) {
                video.showImdbId = showImdbId;
            }
            if (imdbId != null && !imdbId.isBlank()) {
                video.imdbId = imdbId;
            }
            video.dateModified = LocalDateTime.now();
            video.persist();
            if (showImdbId != null && !showImdbId.isBlank() && "episode".equalsIgnoreCase(video.type)) {
                propagateShowImdbId(video, showImdbId);
            }
            if (seasonNumber != null && seasonNumber > 0 && "episode".equalsIgnoreCase(video.type)) {
                propagateSeasonNumber(video, seasonNumber);
            }
            LOGGER.info("Updated metadata for video ID {}: title='{}', series='{}', imdbId='{}', showImdbId='{}', type='{}'", id, title, seriesTitle, imdbId, showImdbId, type);
        }
    }

    /**
     * Propagate a known show IMDb id to the whole series.
     *
     * <p>The show id is a property of the SERIES, not of one episode: once it is known
     * (typed into the metadata correction form, or resolved by enrichment) every
     * episode of that show and the Series row should carry it. Only blank values are
     * filled — a value that is already set is never overwritten, so a wrong id on one
     * episode cannot clobber the rest.
     */
    @Transactional
    public int propagateShowImdbId(Video video, String showImdbId) {
        if (video == null || showImdbId == null || showImdbId.isBlank()) return 0;
        String id = showImdbId.trim();

        String seriesTitle = video.seriesTitle;
        if ((seriesTitle == null || seriesTitle.isBlank()) && video.series != null) {
            seriesTitle = video.series.title;
        }
        if (seriesTitle == null || seriesTitle.isBlank()) return 0;

        try {
            Series series = Series.find("LOWER(title) = ?1", seriesTitle.toLowerCase(java.util.Locale.ROOT)).firstResult();
            if (series == null) series = Series.find("title", seriesTitle).firstResult();
            if (series != null && (series.imdbId == null || series.imdbId.isBlank())) {
                series.imdbId = id;
                series.persist();
                LOGGER.info("Set Series.imdbId for '{}' to {} (propagated from video {})", seriesTitle, id, video.id);
            }
        } catch (Exception e) {
            LOGGER.error("Could not set Series.imdbId for '{}': {}", seriesTitle, e.getMessage(), e);
        }

        int filled = 0;
        for (Video ep : findEpisodesForSeries(seriesTitle)) {
            if (ep.showImdbId == null || ep.showImdbId.isBlank()) {
                ep.showImdbId = id;
                ep.dateModified = LocalDateTime.now();
                ep.persist();
                filled++;
            }
        }
        LOGGER.info("Propagated show IMDb id {} to {} episode(s) of '{}'", id, filled, seriesTitle);
        return filled;
    }

    /**
     * Hide or unhide videos from the Needs Attention panel and from enrichment
     * retries. Reversible: the same call with ignored=false brings them back.
     */
    @Transactional
    public int setMetadataIgnored(List<Long> ids, boolean ignored) {
        if (ids == null || ids.isEmpty()) return 0;
        int updated = 0;
        for (Long id : ids) {
            if (id == null) continue;
            Video v = Video.findById(id);
            if (v == null) continue;
            v.metadataIgnored = ignored;
            v.dateModified = LocalDateTime.now();
            v.persist();
            updated++;
        }
        LOGGER.info("Metadata ignore: set {} video(s) to ignored={}", updated, ignored);
        return updated;
    }

    /**
     * Propagate a season number to the other episodes in the SAME folder.
     *
     * <p>A season folder is the strongest hint available when a show is laid out as
     * "Show/Season 2/..." and the files carry no season tag: correcting one episode
     * manually should fix its folder-mates instead of forcing the same edit per file.
     * Only blank season numbers are filled — a season that is already set is never
     * overwritten — and only episodes directly in that directory are touched.
     */
    @Transactional
    public int propagateSeasonNumber(Video video, Integer seasonNumber) {
        if (video == null || seasonNumber == null || seasonNumber <= 0) return 0;
        String path = video.path;
        if (path == null || path.isBlank()) return 0;

        // Keep the separator the row actually stores (Windows scans keep backslashes):
        // a LIKE prefix built with the wrong separator matches nothing.
        int rawSlash = Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'));
        if (rawSlash <= 0) return 0;
        String rawFolder = path.substring(0, rawSlash + 1);
        String lowerFolder = rawFolder.replace('\\', '/').toLowerCase(java.util.Locale.ROOT);

        List<Video> candidates;
        try {
            // Group by series first instead of LIKE on the path: a backslash path
            // makes a LIKE pattern ambiguous (backslash is an escape character in
            // H2), and the directory check below is done on normalized strings.
            String seriesTitle = video.seriesTitle;
            if (seriesTitle != null && !seriesTitle.isBlank()) {
                candidates = Video.find(
                        "type = 'episode' AND seasonNumber IS NULL AND LOWER(seriesTitle) = LOWER(?1)",
                        seriesTitle).list();
            } else {
                candidates = Video.find("type = 'episode' AND seasonNumber IS NULL").list();
            }
        } catch (Exception e) {
            LOGGER.error("Season propagation: could not list episodes of '{}': {}", rawFolder, e.getMessage(), e);
            return 0;
        }

        int filled = 0;
        for (Video ep : candidates) {
            if (ep.path == null) continue;
            int siblingSlash = Math.max(ep.path.lastIndexOf('/'), ep.path.lastIndexOf('\\'));
            if (siblingSlash <= 0) continue;
            // Same directory only: a LIKE prefix also matches deeper season folders.
            String siblingFolder = ep.path.substring(0, siblingSlash + 1)
                    .replace('\\', '/').toLowerCase(java.util.Locale.ROOT);
            if (!siblingFolder.equals(lowerFolder)) {
                continue;
            }
            ep.seasonNumber = seasonNumber;
            ep.seasonManuallyEdited = true;
            ep.dateModified = LocalDateTime.now();
            ep.persist();
            filled++;
        }
        LOGGER.info("Propagated season {} to {} episode(s) in '{}'", seasonNumber, filled, rawFolder);
        return filled;
    }

    /**
     * Propagate a known series TMDb id to the whole series.
     *
     * <p>For an episode, {@code tmdbId} is the SHOW id (the enrichment URLs look like
     * /tv/{id}/season/{s}/episode/{e}), so one value belongs to every episode of that
     * show. Typing it on one episode used to fix only that episode and leave the rest
     * flagged. Only blank values are filled.
     */
    @Transactional
    public int propagateSeriesTmdbId(Video video, String tmdbId) {
        if (video == null || tmdbId == null || tmdbId.isBlank()) return 0;
        String id = tmdbId.trim();

        String seriesTitle = video.seriesTitle;
        if ((seriesTitle == null || seriesTitle.isBlank()) && video.series != null) {
            seriesTitle = video.series.title;
        }
        if (seriesTitle == null || seriesTitle.isBlank()) return 0;

        try {
            Integer numeric = Integer.valueOf(id);
            Series series = Series.find("LOWER(title) = ?1", seriesTitle.toLowerCase(java.util.Locale.ROOT)).firstResult();
            if (series == null) series = Series.find("title", seriesTitle).firstResult();
            if (series != null && series.tmdbId == null) {
                series.tmdbId = numeric;
                series.persist();
                LOGGER.info("Set Series.tmdbId for '{}' to {} (propagated from video {})", seriesTitle, numeric, video.id);
            }
        } catch (NumberFormatException e) {
            LOGGER.warn("Series TMDb id '{}' for '{}' is not numeric; episodes updated, Series row left alone", id, seriesTitle);
        } catch (Exception e) {
            LOGGER.error("Could not set Series.tmdbId for '{}': {}", seriesTitle, e.getMessage(), e);
        }

        int filled = 0;
        for (Video ep : findEpisodesForSeries(seriesTitle)) {
            if (ep.tmdbId == null || ep.tmdbId.isBlank()) {
                ep.tmdbId = id;
                ep.dateModified = LocalDateTime.now();
                ep.persist();
                filled++;
            }
        }
        LOGGER.info("Propagated series TMDb id {} to {} episode(s) of '{}'", id, filled, seriesTitle);
        return filled;
    }

    /**
     * Hide or unhide every episode of a series at once, for collections whose
     * metadata cannot be resolved episode by episode (mixed folders, multi-season
     * packs). Case-insensitive on the series title.
     */
    @Transactional
    public int setSeriesMetadataIgnored(String seriesTitle, boolean ignored) {
        if (seriesTitle == null || seriesTitle.isBlank()) return 0;
        int updated = Video.update(
                "metadataIgnored = ?1 WHERE type = 'episode' AND LOWER(seriesTitle) = LOWER(?2)",
                ignored, seriesTitle.trim());
        LOGGER.info("Metadata ignore: set {} episode(s) of '{}' to ignored={}", updated, seriesTitle, ignored);
        return updated;
    }

    @Transactional
    public void moveEpisodes(String oldSeriesTitle, String newSeriesTitle) {
        if (oldSeriesTitle == null || newSeriesTitle == null) return;
        
        List<Video> episodes = findEpisodesForSeries(oldSeriesTitle);
        for (Video ep : episodes) {
            ep.seriesTitle = newSeriesTitle;
            ep.seriesTitleManuallyEdited = true; // Mark as manually edited
            ep.dateModified = LocalDateTime.now();
            ep.persist();
        }
        LOGGER.info("Moved {} episodes from series '{}' to '{}'", episodes.size(), oldSeriesTitle, newSeriesTitle);
    }

    @Transactional
    public void updateSeriesTitle(String oldTitle, String newTitle) {
        if (oldTitle == null || newTitle == null) return;
        List<Video> videos = Video.list("seriesTitle = ?1", oldTitle);
        for (Video v : videos) {
            v.seriesTitle = newTitle;
            v.seriesTitleManuallyEdited = true; // Mark as manually edited
            v.persist();
        }
        LOGGER.info("Updated series title from '{}' to '{}' for {} videos", oldTitle, newTitle, videos.size());
    }

    @Transactional
    public void updateSeriesMetadata(String seriesTitle, String posterPath, String backdropPath, String showImdbId) {
        updateSeriesMetadata(seriesTitle, posterPath, backdropPath, showImdbId, (Integer) null);
    }

    @Transactional
    public void updateSeriesMetadata(String seriesTitle, String posterPath, String backdropPath, String showImdbId, Integer tvdbId) {
        updateSeriesMetadata(seriesTitle, posterPath, backdropPath, showImdbId, tvdbId, null);
    }

    @Transactional
    public void updateSeriesMetadata(String seriesTitle, String posterPath, String backdropPath, String showImdbId, Integer tvdbId, Integer tmdbId) {
        if (seriesTitle == null) return;
        List<Video> videos = findEpisodesForSeries(seriesTitle);
        boolean anyIdChanged = false;
        for (Video v : videos) {
            boolean showImdbChanged = isIdChanged(showImdbId, v.showImdbId);
            boolean tvdbChanged = isIdChanged(tvdbId, v.tvdbId);
            boolean tmdbChanged = isIdChanged(tmdbId, v.tmdbId);
            if (showImdbChanged || tvdbChanged || tmdbChanged) {
                anyIdChanged = true;
                String oldShow = v.showImdbId;
                String oldTvdb = v.tvdbId;
                String oldTmdb = v.tmdbId;
                String newShow = showImdbChanged ? showImdbId.trim() : oldShow;
                String newTvdb = tvdbChanged ? String.valueOf(tvdbId) : oldTvdb;
                String newTmdb = tmdbChanged ? String.valueOf(tmdbId) : oldTmdb;
                LOGGER.info("Clearing intro/outro/recap markers for video {} (series='{}' S{}E{}) due to ID change: showImdbId '{}'->'{}', tvdbId '{}'->'{}', tmdbId '{}'->'{}'", v.id, seriesTitle, v.seasonNumber, v.episodeNumber, oldShow, newShow, oldTvdb, newTvdb, oldTmdb, newTmdb);
                v.introStart = null;
                v.introEnd = null;
                v.outroStart = null;
                v.outroEnd = null;
                v.recapStart = null;
                v.recapEnd = null;
                LOGGER.info("Clearing API-derived text for video {} (series='{}' S{}E{}) due to ID change: episodeTitle, overview{}", v.id, seriesTitle, v.seasonNumber, v.episodeNumber, v.titleManuallyEdited ? "" : ", title");
                v.episodeTitle = null;
                v.overview = null;
                if (!v.titleManuallyEdited) v.title = null;
                VideoMetadataService.evictNoDataCache(v.id);
                EnrichmentNegativeCache.evictContaining(oldTmdb);
                EnrichmentNegativeCache.evictContaining(newTmdb);
                EnrichmentNegativeCache.evictContaining(oldShow);
                EnrichmentNegativeCache.evictContaining(newShow);
            }
            if (posterPath != null && !posterPath.isBlank()) v.posterPath = posterPath;
            if (backdropPath != null && !backdropPath.isBlank()) v.backdropPath = backdropPath;
            if (showImdbId != null && !showImdbId.isBlank()) v.showImdbId = showImdbId;
            if (tvdbId != null) v.tvdbId = String.valueOf(tvdbId);
            if (tmdbId != null) v.tmdbId = String.valueOf(tmdbId);
            v.dateModified = LocalDateTime.now();
            v.persist();
        }
        if (anyIdChanged) {
            try {
                Series series = Series.find("title", seriesTitle).firstResult();
                if (series != null && series.overview != null) {
                    LOGGER.info("Clearing API-derived series overview for '{}' due to ID change", seriesTitle);
                    series.overview = null;
                    series.persist();
                }
            } catch (Exception e) {
                LOGGER.error("Failed to clear series overview for '{}': {}", seriesTitle, e.getMessage(), e);
            }
        }
        if (tvdbId != null) {
            try {
                Series series = Series.find("title", seriesTitle).firstResult();
                if (series != null) {
                    series.tvdbId = tvdbId;
                    series.persist();
                    LOGGER.info("Updated Series.tvdbId for '{}' to {}", seriesTitle, tvdbId);
                }
            } catch (Exception e) {
                LOGGER.error("Failed to update Series.tvdbId for '{}': {}", seriesTitle, e.getMessage(), e);
            }
        }
        if (tmdbId != null) {
            try {
                Series series = Series.find("title", seriesTitle).firstResult();
                if (series != null) {
                    series.tmdbId = tmdbId;
                    series.persist();
                    LOGGER.info("Updated Series.tmdbId for '{}' to {}", seriesTitle, tmdbId);
                }
            } catch (Exception e) {
                LOGGER.error("Failed to update Series.tmdbId for '{}': {}", seriesTitle, e.getMessage(), e);
            }
        }
        LOGGER.info("Updated series metadata for '{}' ({} videos)", seriesTitle, videos.size());
    }

    @Transactional
    public int updateSeriesAndRefetchMetadata(String seriesTitle, String posterPath, String backdropPath, String showImdbId) {
        return updateSeriesAndRefetchMetadata(seriesTitle, posterPath, backdropPath, showImdbId, (Integer) null);
    }

    @Transactional
    public int updateSeriesAndRefetchMetadata(String seriesTitle, String posterPath, String backdropPath, String showImdbId, Integer tvdbId) {
        return updateSeriesAndRefetchMetadata(seriesTitle, posterPath, backdropPath, showImdbId, tvdbId, null);
    }

    @Transactional
    public int updateSeriesAndRefetchMetadata(String seriesTitle, String posterPath, String backdropPath, String showImdbId, Integer tvdbId, Integer tmdbId) {
        if (seriesTitle == null) return 0;
        List<Video> videos = findEpisodesForSeries(seriesTitle);
        int queued = 0;
        for (Video v : videos) {
            boolean showImdbChanged = isIdChanged(showImdbId, v.showImdbId);
            boolean tvdbChanged = isIdChanged(tvdbId, v.tvdbId);
            boolean tmdbChanged = isIdChanged(tmdbId, v.tmdbId);
            if (showImdbChanged || tvdbChanged || tmdbChanged) {
                String oldShow = v.showImdbId;
                String oldTvdb = v.tvdbId;
                String oldTmdb = v.tmdbId;
                String newShow = showImdbChanged ? showImdbId.trim() : oldShow;
                String newTvdb = tvdbChanged ? String.valueOf(tvdbId) : oldTvdb;
                String newTmdb = tmdbChanged ? String.valueOf(tmdbId) : oldTmdb;
                LOGGER.info("Clearing intro/outro/recap markers for video {} (series='{}' S{}E{}) due to ID change: showImdbId '{}'->'{}', tvdbId '{}'->'{}', tmdbId '{}'->'{}'", v.id, seriesTitle, v.seasonNumber, v.episodeNumber, oldShow, newShow, oldTvdb, newTvdb, oldTmdb, newTmdb);
                v.introStart = null;
                v.introEnd = null;
                v.outroStart = null;
                v.outroEnd = null;
                v.recapStart = null;
                v.recapEnd = null;
                VideoMetadataService.evictNoDataCache(v.id);
                EnrichmentNegativeCache.evictContaining(oldTmdb);
                EnrichmentNegativeCache.evictContaining(newTmdb);
                EnrichmentNegativeCache.evictContaining(oldShow);
                EnrichmentNegativeCache.evictContaining(newShow);
            }
            LOGGER.info("Clearing API-derived text for video {} (series='{}' S{}E{}) for full refresh: episodeTitle, overview{}", v.id, seriesTitle, v.seasonNumber, v.episodeNumber, v.titleManuallyEdited ? "" : ", title");
            v.episodeTitle = null;
            v.overview = null;
            if (!v.titleManuallyEdited) v.title = null;
            if (posterPath != null && !posterPath.isBlank()) v.posterPath = posterPath;
            if (backdropPath != null && !backdropPath.isBlank()) v.backdropPath = backdropPath;
            if (showImdbId != null && !showImdbId.isBlank()) v.showImdbId = showImdbId;
            if (tvdbId != null) v.tvdbId = String.valueOf(tvdbId);
            if (tmdbId != null) v.tmdbId = String.valueOf(tmdbId);
            v.dateModified = LocalDateTime.now();
            v.enrichmentStatus = Video.EnrichmentStatus.NOT_ATTEMPTED;
            v.persist();
            try {
                thumbnailService.deleteMediaImages(v.id);
                v.posterPath = null;
                v.backdropPath = null;
                v.logoPath = null;
                v.heroPath = null;
                v.stillPath = null;
                v.fanartPath = null;
                v.getEntityManager().merge(v);
            } catch (Exception e) {
                LOGGER.warn("Failed to delete media images for video {}: {}", v.id, e.getMessage());
            }
            videoEnrichmentWorker.queueVideo(v.id);
            queued++;
        }
        try {
            Series series = Series.find("title", seriesTitle).firstResult();
            if (series != null && series.overview != null) {
                LOGGER.info("Clearing API-derived series overview for '{}' for full refresh", seriesTitle);
                series.overview = null;
                series.persist();
            }
        } catch (Exception e) {
            LOGGER.error("Failed to clear series overview for '{}': {}", seriesTitle, e.getMessage(), e);
        }
        if (tvdbId != null) {
            try {
                Series series = Series.find("title", seriesTitle).firstResult();
                if (series != null) {
                    series.tvdbId = tvdbId;
                    series.persist();
                    LOGGER.info("Updated Series.tvdbId for '{}' to {} (refetch path)", seriesTitle, tvdbId);
                }
            } catch (Exception e) {
                LOGGER.error("Failed to update Series.tvdbId for '{}': {}", seriesTitle, e.getMessage(), e);
            }
        }
        if (tmdbId != null) {
            try {
                Series series = Series.find("title", seriesTitle).firstResult();
                if (series != null) {
                    series.tmdbId = tmdbId;
                    series.persist();
                    LOGGER.info("Updated Series.tmdbId for '{}' to {} (refetch path)", seriesTitle, tmdbId);
                }
            } catch (Exception e) {
                LOGGER.error("Failed to update Series.tmdbId for '{}': {}", seriesTitle, e.getMessage(), e);
            }
        }
        LOGGER.info("Updated series metadata and queued {} episodes for background enrichment for '{}'", queued, seriesTitle);
        return queued;
    }

    @Transactional
    public void updateSeriesMetadata(String seriesTitle, String posterPath, String backdropPath, String showImdbId, String logoPath) {
        if (seriesTitle == null) return;
        List<Video> videos = findEpisodesForSeries(seriesTitle);
        for (Video v : videos) {
            if (posterPath != null && !posterPath.isBlank()) v.posterPath = posterPath;
            if (backdropPath != null && !backdropPath.isBlank()) v.backdropPath = backdropPath;
            if (showImdbId != null && !showImdbId.isBlank()) v.showImdbId = showImdbId;
            if (logoPath != null && !logoPath.isBlank()) v.logoPath = logoPath;
            v.dateModified = LocalDateTime.now();
            v.persist();
        }
        LOGGER.info("Updated series metadata for '{}' ({} videos)", seriesTitle, videos.size());
    }

    @Transactional
    public void updateSeriesMetadata(String seriesTitle, String posterPath, String backdropPath) {
        updateSeriesMetadata(seriesTitle, posterPath, backdropPath, (String) null);
    }

    @Transactional
    public void forceReload(String seriesTitle) {
        if (seriesTitle == null || seriesTitle.isBlank()) return;
        // Fresh import must not inherit stale miss-blocks (e.g. from a previously wrong ID):
        // lift blocks matching this show's current IDs so enrichment retries immediately.
        try {
            Series series = Series.find("title", seriesTitle).firstResult();
            if (series != null) {
                if (series.tmdbId != null) EnrichmentNegativeCache.evictContaining(String.valueOf(series.tmdbId));
                EnrichmentNegativeCache.evictContaining(series.imdbId);
            }
        } catch (Exception e) {
            LOGGER.debug("Force reload: could not lift enrichment blocks for '{}': {}", seriesTitle, e.getMessage());
        }
        List<Video> episodes = findEpisodesForSeries(seriesTitle);
        for (Video v : episodes) {
            // Delete dependent records before deleting video to avoid FK violations
            Models.Video.VideoHistory.delete("mediaFile.path = ?1", v.path);
            MediaFile mf = MediaFile.find("path", v.path).firstResult();
            if (mf != null) {
                mf.delete();
            }
            Models.Video.CollectionEntry.delete("video.id = ?1", v.id);
            Models.Video.VideoState.delete("video.id = ?1", v.id);
            Models.Video.VideoGenre.delete("video.id = ?1", v.id);
            v.delete();
        }
        LOGGER.info("Force reloaded all episodes and media files for series: {}", seriesTitle);
    }

    @Transactional
    public void forceReloadMovie(Long videoId) {
        if (videoId == null) return;
        Video video = Video.findById(videoId);
        if (video == null) return;
        // Delete dependent records before deleting video to avoid FK violations
        Models.Video.VideoState.delete("video.id = ?1", videoId);
        Models.Video.VideoGenre.delete("video.id = ?1", videoId);
        Models.Video.SubtitleTrack.delete("video.id = ?1", videoId);
        Models.Video.AudioTrack.delete("video.id = ?1", videoId);
        Models.Video.CollectionEntry.delete("video.id = ?1", videoId);
        Models.Video.VideoHistory.delete("mediaFile.path = ?1", video.path);
        MediaFile mf = MediaFile.find("path", video.path).firstResult();
        if (mf != null) {
            mf.delete();
        }
        video.delete();
        LOGGER.info("Force reloaded video {} and its media file: {}", videoId, video.path);
    }

    /**
     * Clears manual override flags for a video, allowing future scans to update those fields
     */
    @Transactional
    public void clearManualOverrideFlags(Long videoId, boolean clearSeriesTitle, boolean clearTitle) {
        Video video = Video.findById(videoId);
        if (video != null) {
            if (clearSeriesTitle) {
                video.seriesTitleManuallyEdited = false;
            }
            if (clearTitle) {
                video.titleManuallyEdited = false;
            }
            video.persist();
            LOGGER.info("Cleared override flags for video {}: seriesTitle={}, title={}", 
                       videoId, clearSeriesTitle, clearTitle);
        }
    }
    
    /**
     * Clears manual override flags for all episodes of a series
     */
    @Transactional
    public void clearSeriesManualOverrideFlags(String seriesTitle, boolean clearSeriesTitle, boolean clearTitle) {
        List<Video> videos = Video.list("seriesTitle = ?1", seriesTitle);
        for (Video v : videos) {
            if (clearSeriesTitle) v.seriesTitleManuallyEdited = false;
            if (clearTitle) v.titleManuallyEdited = false;
            v.persist();
        }
        LOGGER.info("Cleared override flags for series '{}' ({} videos)", seriesTitle, videos.size());
    }

    // ========== API TRANSACTION-BOUNDARY HELPERS ==========

    /**
     * API transaction-boundary helper: persists the "update video" form in one
     * transaction — the metadata fields plus the optional TMDb ID and intro/outro
     * timestamps. Mirrors the old inline API flow exactly (metadata write first,
     * then the TMDb/intro/outro field writes with {@code video.persist()}).
     */
    @Transactional
    public void updateVideoFields(Long id, String title, String seriesTitle, String episodeTitle, Integer seasonNumber, Integer episodeNumber, String type, String showImdbId, String imdbId, String tmdbId, Double introStart, Double introEnd, Double outroStart, Double outroEnd) {
        updateMetadata(id, title, seriesTitle, episodeTitle, seasonNumber, episodeNumber, type, showImdbId, imdbId);

        // Also update TMDb ID and intro/outro timestamps if provided
        if (tmdbId != null || introStart != null || introEnd != null || outroStart != null || outroEnd != null) {
            Video video = find(id);
            if (video != null) {
                if (tmdbId != null && !tmdbId.isBlank()) video.tmdbId = tmdbId;
                EnrichmentNegativeCache.evictContaining(tmdbId);
                if (introStart != null) video.introStart = introStart;
                if (introEnd != null) video.introEnd = introEnd;
                if (outroStart != null) video.outroStart = outroStart;
                if (outroEnd != null) video.outroEnd = outroEnd;
                video.dateModified = LocalDateTime.now();
                video.persist();
            }
        }
    }

    /**
     * API transaction-boundary helper: applies user search overrides then runs
     * metadata enrichment inside the same transaction. The field mutation MUST
     * happen before {@link VideoMetadataService#fetchAndEnrichMetadata} — the
     * metadata fetch re-reads the same managed entity and would otherwise miss
     * the user's corrections. Returns the enriched video (or null when the id
     * is unknown), safely materialized for use after the transaction ends.
     */
    @Transactional
    public SearchEnrichResult applySearchEnrichOverrides(Long id, String title, String seriesTitle, Integer seasonNumber, Integer episodeNumber, String imdbId, String showImdbId, String tmdbId) {
        Video video = find(id);
        if (video == null) {
            return null;
        }

        int showImdbFilled = 0;
        int tmdbFilled = 0;
        int seasonFilled = 0;

        // Apply overrides — only update non-null, non-blank values the user explicitly set
        if (title != null && !title.isBlank()) video.title = title;
        if (seriesTitle != null && !seriesTitle.isBlank()) video.seriesTitle = seriesTitle;
        if (seasonNumber != null && seasonNumber > 0) {
            video.seasonNumber = seasonNumber;
            video.seasonManuallyEdited = true;
            // A season belongs to the folder: correcting one file fixes its folder-mates.
            seasonFilled = propagateSeasonNumber(video, seasonNumber);
        }
        if (episodeNumber != null && episodeNumber > 0) video.episodeNumber = episodeNumber;
        if (imdbId != null && !imdbId.isBlank()) video.imdbId = imdbId;
        if (tmdbId != null && !tmdbId.isBlank()) {
            video.tmdbId = tmdbId;
            // For an episode this is the SHOW id (the enrichment URL is
            // /tv/{id}/season/{s}/episode/{e}), so every sibling needs it too.
            if ("episode".equalsIgnoreCase(video.type)) {
                tmdbFilled = propagateSeriesTmdbId(video, tmdbId);
            }
        }
        if (showImdbId != null && !showImdbId.isBlank()) {
            video.showImdbId = showImdbId;
            // The show id belongs to the series: hand it to every sibling episode now
            // instead of making the user repeat the correction per episode.
            showImdbFilled = propagateShowImdbId(video, showImdbId);
        }
        video.dateModified = LocalDateTime.now();

        videoMetadataService.fetchAndEnrichMetadata(video);
        return new SearchEnrichResult(video, showImdbFilled, tmdbFilled, seasonFilled);
    }

    /** Everything a manual correction changed, including the rows it cascaded to. */
    public record SearchEnrichResult(Video video, int showImdbEpisodes, int tmdbEpisodes, int seasonEpisodes) {
    }

    /**
     * API transaction-boundary helper: applies verification panel selections to
     * a video inside a transaction. Returns the updated video (or null when the
     * id is unknown).
     */
    @Transactional
    public Video applyVerificationSelections(Long id, Map<String, Object> selections) {
        Video video = find(id);
        if (video == null) {
            return null;
        }
        if (selections.containsKey("title")) {
            video.title = (String) selections.get("title");
            if (selections.containsKey("_titleManual"))
                video.titleManuallyEdited = Boolean.TRUE.equals(selections.get("_titleManual"));
        }
        if (selections.containsKey("seriesTitle")) {
            video.seriesTitle = (String) selections.get("seriesTitle");
            if (selections.containsKey("_seriesTitleManual"))
                video.seriesTitleManuallyEdited = Boolean.TRUE.equals(selections.get("_seriesTitleManual"));
        }
        if (selections.containsKey("episodeTitle")) {
            video.episodeTitle = (String) selections.get("episodeTitle");
        }
        if (selections.containsKey("seasonNumber")) {
            Object val = selections.get("seasonNumber");
            video.seasonNumber = val instanceof Number ? ((Number) val).intValue() : null;
        }
        if (selections.containsKey("episodeNumber")) {
            Object val = selections.get("episodeNumber");
            video.episodeNumber = val instanceof Number ? ((Number) val).intValue() : null;
        }
        if (selections.containsKey("imdbId")) {
            video.imdbId = (String) selections.get("imdbId");
        }
        if (selections.containsKey("showImdbId")) {
            video.showImdbId = (String) selections.get("showImdbId");
        }
        if (selections.containsKey("tmdbId")) {
            video.tmdbId = (String) selections.get("tmdbId");
        }
        video.dateModified = LocalDateTime.now();
        video.persist();
        String showId = (String) selections.get("showImdbId");
        if (showId != null && !showId.isBlank() && "episode".equalsIgnoreCase(video.type)) {
            propagateShowImdbId(video, showId);
        }
        String tmdb = (String) selections.get("tmdbId");
        if (tmdb != null && !tmdb.isBlank() && "episode".equalsIgnoreCase(video.type)) {
            propagateSeriesTmdbId(video, tmdb);
        }
        if (selections.containsKey("seasonNumber") && video.seasonNumber != null
                && video.seasonNumber > 0 && "episode".equalsIgnoreCase(video.type)) {
            propagateSeasonNumber(video, video.seasonNumber);
        }
        return video;
    }

    /**
     * Outcome of {@link #refetchSeriesImages}, mapped by the API back to its
     * original HTTP responses (404/400/200/500) after the migration.
     */
    public record RefetchImagesResult(RefetchStatus status, String message) {
        public enum RefetchStatus { NOT_FOUND, BAD_REQUEST, OK, ERROR }
    }

    /**
     * API transaction-boundary helper: force-refetch TMDB images for a series and
     * apply the fresh artwork to every episode. Runs in a transaction so the
     * episode mutations (including {@code video.persist()}) are committed before
     * the entities are handed back to the API layer.
     */
    @Transactional
    public RefetchImagesResult refetchSeriesImages(String seriesTitle) {
        List<Video> episodes = findEpisodesForSeries(seriesTitle);
        if (episodes.isEmpty()) {
            return new RefetchImagesResult(RefetchImagesResult.RefetchStatus.NOT_FOUND, "Series not found");
        }

        Video representative = episodes.get(0);
        String type = representative.type != null ? representative.type : "episode";
        String title = "episode".equalsIgnoreCase(type) && representative.seriesTitle != null
                ? representative.seriesTitle
                : (representative.title != null ? representative.title : representative.seriesTitle);

        if (title == null || title.isBlank()) {
            return new RefetchImagesResult(RefetchImagesResult.RefetchStatus.BAD_REQUEST, "No title available for image fetch");
        }

        try {
            VideoMetadataService.MediaImages tmdbImages = videoMetadataService.fetchMediaImages(type, title, representative.releaseYear,
                    representative.seriesTitle, representative.seasonNumber, representative.episodeNumber);
            LOGGER.info("[RefetchImages] TMDB result for '{}': poster={}, backdrop={}, logo={}, hero={}, still={}", title, tmdbImages.posterPath().isPresent(), tmdbImages.backdropPath().isPresent(), tmdbImages.logoPath().isPresent(), tmdbImages.heroPath().isPresent(), tmdbImages.stillPath().isPresent());
            ThumbnailService.MediaImages localImages = new ThumbnailService.MediaImages(
                    tmdbImages.posterPath(), tmdbImages.logoPath(),
                    tmdbImages.backdropPath(), tmdbImages.heroPath(),
                    tmdbImages.stillPath());

            // Force refetch: delete existing image files so they get re-downloaded
            Path thumbnailsDir = thumbnailService.getThumbnailDirectory();
            for (String suffix : new String[]{"poster", "logo", "backdrop", "hero", "still"}) {
                for (String ext : new String[]{".webp", ".jpg", ".png", ".gif"}) {
                    Path existing = thumbnailsDir.resolve(representative.id + "_" + suffix + ext);
                    try { Files.deleteIfExists(existing); } catch (Exception ignored) {}
                }
            }

            ThumbnailService.MediaImagePaths paths = thumbnailService.downloadMediaImages(representative.id, localImages);
            LOGGER.info("[RefetchImages] Downloaded paths for video {}: poster={}, backdrop={}, logo={}, hero={}, still={}", representative.id, paths.posterPath(), paths.backdropPath(), paths.logoPath(), paths.heroPath(), paths.stillPath());

            LOGGER.info("[RefetchImages] Updating {} episodes for series '{}'", episodes.size(), seriesTitle);
            int updated = 0;
            for (Video v : episodes) {
                boolean changed = false;
                if (paths.posterPath() != null) { v.posterPath = paths.posterPath(); changed = true; }
                if (paths.backdropPath() != null) { v.backdropPath = paths.backdropPath(); changed = true; }
                if (paths.logoPath() != null) { v.logoPath = paths.logoPath(); changed = true; }
                if (paths.heroPath() != null) { v.heroPath = paths.heroPath(); changed = true; }
                if (paths.stillPath() != null) { v.stillPath = paths.stillPath(); changed = true; }
                if (changed) {
                    v.dateModified = LocalDateTime.now();
                    v.persist();
                    updated++;
                }
            }

            String safeTitle = seriesTitle.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;");
            LOGGER.info("Refetched images for series '{}': updated {} episodes", seriesTitle, updated);
            return new RefetchImagesResult(RefetchImagesResult.RefetchStatus.OK, "Refetched images for '" + safeTitle + "'. Updated " + updated + " episodes.");
        } catch (Exception e) {
            LOGGER.error("Failed to refetch images for series '{}': {}", seriesTitle, e.getMessage(), e);
return new RefetchImagesResult(RefetchImagesResult.RefetchStatus.ERROR, "Failed to refetch images: " + e.getMessage());
        }
    }

    private boolean isIdChanged(String incoming, String stored) {
        if (incoming == null || incoming.isBlank()) return false;
        String nIncoming = incoming.trim();
        String nStored = stored != null ? stored.trim() : null;
        if (nStored == null || nStored.isBlank()) return true;
        return !nIncoming.equals(nStored);
    }

    private boolean isIdChanged(Integer incoming, String stored) {
        if (incoming == null) return false;
        String nIncoming = String.valueOf(incoming).trim();
        if (nIncoming.isBlank()) return false;
        String nStored = stored != null ? stored.trim() : null;
        if (nStored == null || nStored.isBlank()) return true;
        return !nIncoming.equals(nStored);
    }

    public List<Video> personalizeVideoRecommendations(List<Video> videos, Long userId) {
        // In a real implementation, this would use:
        // - User's watch history
        // - User's favorite genres
        // - User's ratings
        // - Machine learning recommendations
        
        // For now, just return the original videos
        return videos;
    }
    
    public long countByGenre(String genreSlug) {
        Genre genre = Genre.find("slug", genreSlug).firstResult();
        if (genre == null) {
            return 0;
        }
        
        // Use a simple approach - this is a placeholder for proper counting
        try {
            return findByGenre(genreSlug, 1, Integer.MAX_VALUE).size();
        } catch (Exception e) {
            return 0;
        }
    }
    
    public long countByMultipleGenres(List<String> genreSlugs) {
        if (genreSlugs == null || genreSlugs.isEmpty()) {
            return 0;
        }
        
        // Use a simple approach - this is a placeholder for proper counting
        try {
            return findByMultipleGenres(genreSlugs, 1, Integer.MAX_VALUE).size();
        } catch (Exception e) {
            return 0;
        }
    }

        // Legacy methods for Episode/Show conversion removed - using unified Video entity

        // Legacy converter methods removed - using unified Video entity

    public Long getEffectiveDefaultAudioTrackId(Video video) {
        if (video == null) return null;
        if (video.defaultAudioTrackId != null) return video.defaultAudioTrackId;
        if (video.audioTracks == null || video.audioTracks.isEmpty()) return null;
        String preferredLang = video.preferredAudioLanguage != null && !video.preferredAudioLanguage.isBlank()
                ? video.preferredAudioLanguage : "eng";
        try {
            AudioTrack best = audioPreferenceEngine.selectBestAudioTrack(video.audioTracks, preferredLang);
            return best != null ? best.id : null;
        } catch (Exception e) {
            LOGGER.warn("Failed to compute effective audio track for video {}: {}", video.id, e.getMessage(), e);
            return null;
        }
    }

    private void ensureEffectiveAudioPreference(Video item) {
        if (item == null || item.defaultAudioTrackId != null) return;
        if (item.audioTracks == null || item.audioTracks.isEmpty()) return;
        Long effectiveId = getEffectiveDefaultAudioTrackId(item);
        if (effectiveId != null) {
            item.defaultAudioTrackId = effectiveId;
            AudioTrack best = item.audioTracks.stream().filter(t -> effectiveId.equals(t.id)).findFirst().orElse(null);
            if (best != null && best.languageCode != null) {
                item.preferredAudioLanguage = best.languageCode;
            }
            LOGGER.info("Applied audio auto-selection for video {} -> track {}", item.id, effectiveId);
        }
    }
    }
