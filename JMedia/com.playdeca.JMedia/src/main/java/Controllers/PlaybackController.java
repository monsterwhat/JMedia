package Controllers;

import API.WS.MusicSocket;
import Models.DTOs.DjSettingsDTO;
import Models.Music.PlaybackHistory;
import Models.Music.PlaybackState;
import Models.Music.Playlist;
import Models.Settings.Profile;
import Models.Settings.Settings;
import Models.Music.Song;
import Services.AudioAnalysisService;
import Services.DjTransitionService;
import Services.DjTransitionService.DjTransition;
import Services.PlaybackHistoryService;
import Services.PlaylistService;
import Services.ProfileService;
import Services.SongService;
import jakarta.annotation.PostConstruct;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.context.control.RequestContextController;
import jakarta.inject.Inject;
import jakarta.transaction.Transactional;
import java.time.LocalDateTime;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.List;
import java.util.Map;
import java.util.UUID;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.logging.Logger;
import java.util.stream.Collectors;

@ApplicationScoped
public class PlaybackController {

    static boolean shouldUseRegularCrossfade(boolean djActive, Boolean djTransitionPlanned) {
        return !djActive || Boolean.TRUE.equals(djTransitionPlanned);
    }

    private final Map<Long, PlaybackState> memoryStates = new ConcurrentHashMap<>();

    // Identifies this application boot. Every state broadcast carries it, so a
    // client that sees a different value knows the state it just received came
    // from a restarted server that reloaded the persisted (and forced-paused)
    // snapshot, not from a real pause.
    private static final String SERVER_BOOT_ID = UUID.randomUUID().toString();

    // Safety net against a client-side DJ crossfade race: never accept DJ
    // transition-started calls closer than this. Normal tracks are minutes
    // long; the guard only blocks runaway skip loops.
    private final Map<Long, Long> lastDjTransitionStartedAt = new ConcurrentHashMap<>();
    private static final long MIN_DJ_TRANSITION_GAP_MS = 15_000L;

    // Tracks the most recent songs playback advanced FROM per profile, so a late
    // client "song ended" echo (onended -> POST /next) can be deduplicated.
    // Without this, the server advances once on its own 500ms tick AND again when
    // the client's audio element fires 'ended', skipping the next song.
    private static final long ADVANCE_ECHO_WINDOW_MS = 2000;
    private final Map<Long, Deque<AdvanceRecord>> recentAdvances = new ConcurrentHashMap<>();

    @Inject
    PlaybackPersistenceController playbackPersistenceController;
    @Inject
    PlaybackQueueController playbackQueueController;
    @Inject
    SettingsController currentSettings;
    @Inject
    SongService songService;
    @Inject
    PlaylistService playlistService;
    @Inject
    PlaybackHistoryService playbackHistoryService;
    @Inject
    MusicSocket ws;
    @Inject
    ProfileService profileService;
    @Inject
    AudioAnalysisService audioAnalysisService;
    @Inject
    DjTransitionService djTransitionService;
    @Inject
    RequestContextController requestContextController;

    private ScheduledExecutorService scheduler;
    private final Map<Long, ScheduledFuture<?>> playbackTasks = new ConcurrentHashMap<>();
    private final Map<Long, Long> lastBroadcastTime = new ConcurrentHashMap<>();
    private static final long BROADCAST_THROTTLE_MS = 250; // Max one broadcast every 250ms per profile
    private static final long PLAYBACK_UPDATE_INTERVAL_MS = 500; // Update every 500ms to prevent stream jumping
    /**
     * How long the server waits past the DJ exit point for the client to report
     * {@code /transition-started} before advancing on its own.
     * <p>
     * The client owns the mix: it fires when its own element reaches the exit,
     * and a lagging element legitimately reaches it later than the server clock.
     * The previous 10 s window fired first under a ~20 s drift, and the
     * beat-aligned transition degraded into a manual fade. 30 s covers a stalled
     * or drifting element while still recovering from a dead client.
     */
    private static final double DJ_CLIENT_GRACE_SECONDS = 30.0;

    private static final Logger LOGGER = Logger.getLogger(PlaybackController.class.getName());

    private static class AdvanceRecord {
        final Long songId;
        final long timestampMs;

        AdvanceRecord(Long songId, long timestampMs) {
            this.songId = songId;
            this.timestampMs = timestampMs;
        }
    }

    public PlaybackController() {
        System.out.println("[PlaybackController] PlaybackController instance created");
    }

    @PostConstruct
    public void init() {
        scheduler = Executors.newSingleThreadScheduledExecutor();
        System.out.println("[PlaybackController] PlaybackController initialized.");
    }

    @jakarta.annotation.PreDestroy
    public void shutdownScheduler() {
        playbackTasks.values().forEach(task -> task.cancel(true));
        if (scheduler != null) {
            scheduler.shutdownNow();
        }
    }

    private synchronized void startPlaybackTimer(Long profileId) {
        ScheduledFuture<?> task = playbackTasks.get(profileId);
        if (task != null && !task.isDone()) {
            task.cancel(false); // Allow current task to complete if running
        }

        task = scheduler.scheduleAtFixedRate(() -> {
            // Scheduler threads lack a request context, which NOT_SUPPORTED reads (ProfileService.findById) require.
            requestContextController.activate();
            try {
                processPlaybackTick(profileId);
            } finally {
                requestContextController.deactivate();
            }
        }, 0, PLAYBACK_UPDATE_INTERVAL_MS, TimeUnit.MILLISECONDS);
        playbackTasks.put(profileId, task);
        LOGGER.info("Playback timer started for profile: " + profileId);
    }

    protected synchronized void processPlaybackTick(Long profileId) {
        try {
            PlaybackState st = getState(profileId);
            if (st.isPlaying() && st.getCurrentSongId() != null) {
                double newTime = st.getCurrentTime() + (PLAYBACK_UPDATE_INTERVAL_MS / 1000.0);
                
                int crossfadeDuration = st.getCrossfadeDuration() != null ? st.getCrossfadeDuration() : 0;
                double crossfadeThreshold = st.getDuration() - crossfadeDuration;
                
                // REMOVED: DJ Mode auto-activation on Smart Shuffle
                // DJ Mode is now SEPARATED from Smart Shuffle - it stays in whatever state the user set
                // Users can toggle DJ Mode independently, even when Smart Shuffle is off
                
                // Check if we've reached the transition point
                // DJ Mode: wait until djExitTime + crossfadeDuration to give frontend time to crossfade
                if (Boolean.TRUE.equals(st.getDjModeActive()) && Boolean.TRUE.equals(st.getDjTransitionPlanned()) && st.getDjExitTime() != null && st.getDuration() > 0) {
                    // Wait for the planned fade (1-6 s), not the global crossfade
                    // that DJ Mode sets to 8 s.
                    int djFade = st.getDjTransitionCrossfade() != null && st.getDjTransitionCrossfade() > 0
                            ? st.getDjTransitionCrossfade() : crossfadeDuration;
                    double djAdvanceTime = st.getDjExitTime() + djFade;
                    if (newTime >= djAdvanceTime) {
                        // Don't advance here — frontend handles the transition via /transition-started/
                        // This prevents a double-advance race where the timer also calls handleSongEnded()
                        // and skips past the DJ-planned next song.
                        // 30-second safeguard: if the client never reports back, fall back to advance.
                        if (newTime >= djAdvanceTime + DJ_CLIENT_GRACE_SECONDS) {
                            System.out.println("[DJ] Frontend did not report the transition within "
                                    + (int) DJ_CLIENT_GRACE_SECONDS + "s, falling back to server-side advance");
                            handleSongEnded(profileId);
                        } else {
                            st.setCurrentTime(newTime);
                            broadcastStateIfNecessary(st, profileId);
                        }
                    } else {
                        st.setCurrentTime(newTime);
                        broadcastStateIfNecessary(st, profileId);
                    }
                } else if (shouldUseRegularCrossfade(Boolean.TRUE.equals(st.getDjModeActive()),
                        st.getDjTransitionPlanned())
                        && crossfadeDuration > 0 && st.getDuration() > crossfadeDuration
                        && newTime >= crossfadeThreshold && st.getDuration() > 0) {
                    // Regular crossfade point reached
                    handleSongEnded(profileId);
                } else if (newTime >= st.getDuration() && st.getDuration() > 0) {
                    // Song ended naturally with no crossfade
                    handleSongEnded(profileId);
                } else {
                    st.setCurrentTime(newTime);
                    broadcastStateIfNecessary(st, profileId);
                }
            }
        } catch (Exception e) {
            LOGGER.log(java.util.logging.Level.SEVERE, "Error in playback timer task for profile " + profileId, e);
        }
    }

    private synchronized void broadcastStateIfNecessary(PlaybackState state, Long profileId) {
        long now = System.currentTimeMillis();
        Long lastBroadcast = lastBroadcastTime.get(profileId);

        if (lastBroadcast == null || (now - lastBroadcast) >= BROADCAST_THROTTLE_MS) {
            updateState(profileId, state, true); // Broadcast state
            lastBroadcastTime.put(profileId, now);
        }
    }
    
    /**
     * Clear DJ transition plan from state.
     */
    private void clearDjTransitionPlan(PlaybackState st) {
        st.setDjNextSongId(null);
        st.setDjEntryTime(null);
        st.setDjExitTime(null);
        st.setDjTransitionPlanned(null); // Use null to indicate "not yet attempted"
        st.setDjTransitionConfidence(null);
        st.setDjTransitionCrossfade(null);
        st.setDjTransitionRate(null);
        st.setDjTransitionReason(null);
    }
    
    /**
     * Check if current time is near the end of the song (within trigger percent)
     */
    private boolean isTimeNearEnd(double duration, double currentTime, int triggerPercent) {
        double endThreshold = duration * (100.0 - triggerPercent) / 100.0;
        return currentTime >= endThreshold;
    }

    private synchronized void stopPlaybackTimer(Long profileId) {
        ScheduledFuture<?> task = playbackTasks.remove(profileId);
        lastBroadcastTime.remove(profileId); // Clean up broadcast tracking
        if (task != null && !task.isDone()) {
            task.cancel(false); // Allow current task to complete if running
            LOGGER.info("Playback timer stopped for profile: " + profileId);
        }
    }

    // -----------------------------
    // Playback state methods
    // -----------------------------
    public synchronized PlaybackState getState(Long profileId) {
        return memoryStates.computeIfAbsent(profileId, id -> {
            PlaybackState state = playbackPersistenceController.loadState(id);
            if (state == null) {
                state = new PlaybackState();
            }

            if (!state.getCue().isEmpty() && state.getCurrentSongId() == null) {
                state.setCurrentSongId(state.getCue().get(0));
                state.setCueIndex(0);
            }

            if (state.getCurrentSongId() == null && !state.getCue().isEmpty()) {
                state.setCurrentSongId(state.getCue().get(0));
                state.setCueIndex(0);
            }

            state.setPlaying(false);
            // Default NULL djModeActive to false (existing DB rows have NULL)
            if (state.getDjModeActive() == null) {
                state.setDjModeActive(false);
            }
            // Default NULL DJ settings fields (existing DB rows have NULL)
            if (state.getDjGenrePool() == null) {
                state.setDjGenrePool(new ArrayList<>());
            }
            if (state.getDjSongsPerGenre() == null) {
                state.setDjSongsPerGenre(0);
            }
            if (state.getDjCrossfadeOverride() == null) {
                state.setDjCrossfadeOverride(-1);
            }
            if (state.getDjStrictness() == null) {
                state.setDjStrictness("MEDIUM");
            }
            if (state.getDjBpmMin() == null) {
                state.setDjBpmMin(0);
            }
            if (state.getDjBpmMax() == null) {
                state.setDjBpmMax(0);
            }
            if (state.getCrossfadeDuration() == null) {
                state.setCrossfadeDuration(0);
            }
            if (state.getOriginalCrossfadeDuration() == null) {
                state.setOriginalCrossfadeDuration(0);
            }
            if (state.getDjMaxConsecutiveByArtist() == null) {
                state.setDjMaxConsecutiveByArtist(0);
            }
            if (state.getDjSkipsBeforeGenreChange() == null) {
                state.setDjSkipsBeforeGenreChange(1);
            }
            if (state.getDjYearMin() == null) {
                state.setDjYearMin(0);
            }
            if (state.getDjYearMax() == null) {
                state.setDjYearMax(0);
            }
            // Queues created before the window cap can hold the whole library
            // (e.g. 13k). Trim once on load; the next persist saves the window.
            if (state.getCue() != null && state.getCue().size() > 502) {
                playbackQueueController.enforceQueueWindow(state);
            }
            state.setServerBootId(SERVER_BOOT_ID);
            System.out.println("[PlaybackController] Initial state loaded for profile " + profileId + ": " + safeSummary(state, profileId));
            return state;
        });
    }

    public synchronized void updateState(Long profileId, PlaybackState newState, boolean shouldBroadcast) {
        PlaybackState currentState = memoryStates.get(profileId);
        if (currentState == null) {
            currentState = playbackPersistenceController.loadState(profileId);
            if (currentState == null) {
                currentState = new PlaybackState();
            }
            memoryStates.put(profileId, currentState);
        }

        if (newState.getCurrentSongId() != null) {
            Song currentSong = songService.find(newState.getCurrentSongId());
            if (currentSong != null) {
                newState.setArtistName(currentSong.getArtist());
                newState.setSongName(currentSong.getTitle());
                newState.setDuration(currentSong.getDurationSeconds());
            } else {
                newState.setArtistName("Unknown Artist");
                newState.setSongName("Unknown Title");
                newState.setDuration(0);
            }
        }

        // REMOVED: The logic that restored old time when new time was 0.
        // This was causing manual seeks to 0:00 to be ignored/overwritten.
        
        newState.setServerTime(System.currentTimeMillis());
        newState.setServerBootId(SERVER_BOOT_ID);
        if (newState.getCue() == null) {
            newState.setCue(new ArrayList<>());
        }
        if (newState.getLastSongs() == null) {
            newState.setLastSongs(new ArrayList<>());
        }

        memoryStates.put(profileId, newState); // Update the map with the new state

        newState.setLastUpdateTime(System.currentTimeMillis()); // Set timestamp for latency compensation
        playbackPersistenceController.maybePersist(profileId, newState); // persist only

        if (shouldBroadcast && ws != null) {
            ws.broadcastAll(newState, profileId);
        }
    }

    public synchronized void selectSong(Long id, Long profileId) {
        if (id == null) {
            LOGGER.warning("selectSong called with a null song id for profile " + profileId);
            return;
        }
        PlaybackState st = getState(profileId);
        // Compare against the real selected id, NOT getCurrentSong(): that method
        // falls back to cue[0] for display, so right after a queue-all it reports
        // the first queued song as "current" and this method would only toggle
        // play/pause instead of selecting it (currentSongId stayed null).
        Long currentId = st.getCurrentSongId();
        Song current = currentId != null ? findSong(currentId) : null;

        // DJ Mode is now INDEPENDENT of Smart Shuffle - do NOT disable it when selecting songs
        // DJ Mode stays in whatever state the user set it
        clearDjTransitionPlan(st);

        if (current != null && current.id.equals(id)) {
            // Toggle play/pause
            st.setPlaying(!st.isPlaying());
            LOGGER.info("Playback toggled for song: " + current.getTitle());
            if (st.isPlaying()) {
                startPlaybackTimer(profileId);
            } else {
                stopPlaybackTimer(profileId);
            }
        } else {
            // Save the current song to history before selecting a new one
            if (st.getCurrentSongId() != null) {
                Song finishedSong = findSong(st.getCurrentSongId());
                if (finishedSong != null) {
                    playbackHistoryService.add(finishedSong, profileId);
                    // Broadcast history update to all connected clients
                    ws.broadcastHistoryUpdate(profileId);
                }
            }

            st.setCurrentSongId(id);
            Song newSong = findSong(id);
            st.setArtistName(newSong != null ? newSong.getArtist() : "Unknown Artist");
            st.setSongName(newSong != null ? newSong.getTitle() : "Unknown Title");
            st.setDuration(newSong != null ? newSong.getDurationSeconds() : 0);
            st.setPlaying(true);
            st.setCurrentTime(0);
            // Manual selection: ask Smart Shuffle to re-target the next pick to
            // this song (one-shot). The queue itself is not rebuilt here.
            if (st.getShuffleMode() == PlaybackState.ShuffleMode.SMART_SHUFFLE) {
                st.setSmartShuffleRetargetPending(true);
            }
            LOGGER.info("Song selected: " + (newSong != null ? newSong.getTitle() : "Unknown Title"));
            if (newSong != null) {
                playbackQueueController.songSelected(newSong.id, profileId);
            }

            addSongToCueIfNotPresent(st, id, profileId);

            // FIX: Update the cue index to match the selected song
            if (st.getCue() != null) {
                st.setCueIndex(st.getCue().indexOf(id));
            }
            
            // Plan DJ Mode transition immediately for the selected song (independent of Smart Shuffle)
            if (Boolean.TRUE.equals(st.getDjModeActive())) {
                planDjTransitionForNewSong(st, profileId);
            }
            
            startPlaybackTimer(profileId); // Start timer for new song
        }

        updateState(profileId, st, true);
        System.out.println("Updated Selection for profile: " + profileId);
    }

    private void addSongToCueIfNotPresent(PlaybackState st, Long songId, Long profileId) {
        List<Long> songIds = new ArrayList<>();
        songIds.add(songId);
        playbackQueueController.addToQueue(st, songIds, false, profileId);
    }

    private synchronized void stopPlayback(Long profileId) {
        PlaybackState st = getState(profileId);
        playbackQueueController.clear(st, profileId);
        stopPlaybackTimer(profileId); // Stop the timer when playback is stopped
        updateState(profileId, st, true);
    }

    private void handleAction(com.fasterxml.jackson.databind.JsonNode node, Long profileId) {
        String action = node.get("type").asText();
        PlaybackState state = getState(profileId);

        switch (action) {
            case "seek":
                if (node.has("value")) {
                    setSeconds(node.get("value").asDouble(), profileId);
                }
                break;
            case "volume":
                if (node.has("value")) {
                    state.setVolume((float) node.get("value").asDouble());
                }
                break;
            case "toggle-play":
                togglePlay(profileId);
                break;
            case "next":
                next(profileId);
                break;
            case "previous":
                previous(profileId);
                break;
            case "song_ended": // New case for natural song end
                handleSongEnded(profileId);
                break;
            case "shuffle":
                toggleShuffle(profileId);
                break;
            case "repeat":
                toggleRepeat(profileId);
                break;
        }

        // Persist throttled to DB
        playbackPersistenceController.maybePersist(profileId, state);
    }

    // -----------------------------
    // Playlist + Song helpers
    // -----------------------------
    public Playlist findPlaylist(Long id) {
        return playlistService.find(id);
    }

    public Playlist findPlaylistWithSongs(Long id) {
        return playlistService.findWithSongs(id);
    }

    public List<Playlist> getPlaylists() {
        return playlistService.findAll();
    }

    public List<Playlist> getPlaylistsForProfile(Long profileId) {
        Profile profile = profileService.findById(profileId);
        if (profile == null) {
            return List.of();
        }
        return playlistService.findAllForProfile(profile);
    }

    public List<Playlist> getPlaylistsWithSongStatus(Long songId) {
        return playlistService.findAllWithSongStatus(songId);
    }

    public void createPlaylist(Playlist playlist) {
        playlistService.save(playlist);
    }

    public void updatePlaylist(Playlist playlist) {
        playlistService.save(playlist);
    }

    public void deletePlaylist(Playlist playlist) {
        playlistService.delete(playlist);
    }

    public Playlist getSelectedPlaylist(Long id) {
        return id == null ? null : playlistService.find(id);
    }

    public List<Song> getSongs() {
        return songService.findAll();
    }

    public SongService.PaginatedSongs getSongs(int page, int limit, String search, String sortBy, String sortDirection) {
        return songService.findAll(page, limit, search, sortBy, sortDirection);
    }

    public SongService.PaginatedSongs getSongs(int page, int limit, String search, String sortBy,
                                               String sortDirection, String letter) {
        return songService.findAll(page, limit, search, sortBy, sortDirection, letter);
    }

    public java.util.Map<String, Long> getLetterCounts() {
        return songService.countByInitialLetter();
    }

    public PlaylistService.PaginatedPlaylistSongs getSongsByPlaylist(Long playlistId, int page, int limit, String search, String sortBy, String sortDirection) {
        return playlistService.findSongsByPlaylist(playlistId, page, limit, search, sortBy, sortDirection);
    }

    public PlaylistService.PaginatedPlaylistSongs getSongsByPlaylist(Long playlistId, int page, int limit, String search,
                                                                     String sortBy, String sortDirection, String letter) {
        return playlistService.findSongsByPlaylist(playlistId, page, limit, search, sortBy, sortDirection, letter);
    }

    public Song findSong(Long id) {
        return songService.find(id);
    }

    public Settings getSettings() {
        return currentSettings.getOrCreateSettings();
    }

    private String safeSummary(PlaybackState s, Long profileId) {
        if (s == null) {
            return "null for profile " + profileId;
        }
        return String.format("{profileId=%d, playing=%s, songId=%s, time=%.2f, vol=%.2f}",
                profileId, s.isPlaying(), s.getCurrentSongId(), s.getCurrentTime(), s.getVolume());
    }

    private void recordAdvanceFrom(Long profileId, Long songId) {
        if (songId == null) return;
        Deque<AdvanceRecord> records = recentAdvances.computeIfAbsent(profileId, k -> new ArrayDeque<>());
        long now = System.currentTimeMillis();
        records.addFirst(new AdvanceRecord(songId, now));
        while (!records.isEmpty() && now - records.peekLast().timestampMs > ADVANCE_ECHO_WINDOW_MS) {
            records.pollLast();
        }
    }

    private boolean isEchoAdvance(Long profileId, Long endedSongId) {
        if (endedSongId == null) return false;
        Deque<AdvanceRecord> records = recentAdvances.get(profileId);
        if (records == null) return false;
        long now = System.currentTimeMillis();
        for (AdvanceRecord record : records) {
            if (record.songId.equals(endedSongId) && now - record.timestampMs <= ADVANCE_ECHO_WINDOW_MS) {
                return true;
            }
        }
        return false;
    }

    // Helper method to advance song
    private synchronized void advanceSong(boolean forward, boolean fromSongEnd, Long profileId) {
        PlaybackState st = getState(profileId);
        recordAdvanceFrom(profileId, st.getCurrentSongId());

        // Handle RepeatMode.ONE when song ends naturally.
        // Intentional semantics: only a NATURAL end (fromSongEnd=true) repeats the
        // current song. A manual next/previous (fromSongEnd=false) still advances,
        // matching the behavior of most players where the skip button overrides ONE.
        if (fromSongEnd && st.getRepeatMode() == PlaybackState.RepeatMode.ONE) {
            st.setCurrentTime(0);
            st.setPlaying(true);
            st.setDjEntryTime(null);
            // Repeat ONE loops the same song id, so only the position version can
            // tell other devices that the track restarted.
            st.setPositionVersion(st.getPositionVersion() + 1);
            updateState(profileId, st, true);
            return;
        }

        // Iterative approach to handle missing songs without recursion depth issues
        int maxAttempts = 2000;
        for (int attempt = 0; attempt < maxAttempts; attempt++) {
            boolean skippedEarly = false;
            if (!fromSongEnd && st.getDuration() > 0) {
                double percentPlayed = (st.getCurrentTime() / st.getDuration()) * 100.0;
                if (percentPlayed < 20.0) {
                    skippedEarly = true;
                }
            }

            Long nextSongId = playbackQueueController.advance(st, forward, skippedEarly, !fromSongEnd, profileId);

            if (nextSongId == null) {
                if (!forward && st.getRepeatMode() == PlaybackState.RepeatMode.ALL) {
                    // We reached the beginning of the queue and want to go previous.
                    // History fallback is gated on RepeatMode.ALL: with Repeat OFF the
                    // queue is a bounded, once-through list, so "previous" at the head
                    // must STOP rather than teleport to an unrelated recently-played
                    // song from a different playlist/context.
                    List<Long> historyIds = playbackHistoryService.getRecentlyPlayedSongIds(10, profileId);
                    if (!historyIds.isEmpty()) {
                        Long songIdToPlay = null;
                        for (Long hId : historyIds) {
                            if (!hId.equals(st.getCurrentSongId())) {
                                songIdToPlay = hId;
                                break;
                            }
                        }
                        
                        if (songIdToPlay != null) {
                            Song historySong = findSong(songIdToPlay);
                            if (historySong != null) {
                                st.setCurrentSongId(songIdToPlay);
                                st.setArtistName(historySong.getArtist());
                                st.setSongName(historySong.getTitle());
                                st.setDuration(historySong.getDurationSeconds());
                                st.setPlaying(true);
                                st.setCurrentTime(0);
                                updateState(profileId, st, true);
                                return;
                            }
                        }
                    }
                }
                
                LOGGER.info("No next song found for profile " + profileId + ". Stopping playback."
                        + " [cueSize=" + (st.getCue() == null ? -1 : st.getCue().size())
                        + " cueIndex=" + st.getCueIndex()
                        + " repeat=" + st.getRepeatMode()
                        + " shuffle=" + st.getShuffleMode()
                        + " djMode=" + st.getDjModeActive()
                        + " currentSong=" + st.getCurrentSongId() + "]");
                stopPlaybackTimer(profileId);
                st.setPlaying(false);
                st.setCurrentSongId(null);
                updateState(profileId, st, true);
                return;
            }

            // Guard against re-emitting the same song on a natural track end: a finished
            // track must advance exactly once. If the queue handed back the current song
            // id, skip it and stop/retry rather than restarting the same song.
            if (fromSongEnd && nextSongId.equals(st.getCurrentSongId()) && st.getRepeatMode() != PlaybackState.RepeatMode.ALL) {
                LOGGER.warning("advanceSong resolved to the current song on natural end; forcing stop to avoid double restart.");
                stopPlaybackTimer(profileId);
                st.setPlaying(false);
                st.setCurrentSongId(null);
                st.setDjEntryTime(null);
                updateState(profileId, st, true);
                return;
            }

            Song newSong = findSong(nextSongId);
            if (newSong != null) {
                // Found a valid song!
                if (st.getCurrentSongId() != null && !st.getCurrentSongId().equals(nextSongId)) {
                    Song currentSong = findSong(st.getCurrentSongId());
                    if (currentSong != null) {
                        playbackHistoryService.add(currentSong, profileId);
                        ws.broadcastHistoryUpdate(profileId);
                    }
                }

                st.setCurrentSongId(nextSongId);
                st.setArtistName(newSong.getArtist());
                st.setSongName(newSong.getTitle());
                st.setDuration(newSong.getDurationSeconds());
                st.setPlaying(true);
                
                // Use DJ entry time if planned, otherwise start at 0
                Double entryTime = st.getDjEntryTime();
                st.setCurrentTime(entryTime != null ? entryTime : 0.0);
                st.setDjEntryTime(null);
                
                // Plan DJ Mode transition if active (independent of Smart Shuffle)
                if (Boolean.TRUE.equals(st.getDjModeActive())) {
                    // Ensure crossfade is set for DJ mode (default 8s)
                    if (st.getCrossfadeDuration() == null || st.getCrossfadeDuration() == 0) {
                        st.setCrossfadeDuration(8);
                    }
                    clearDjTransitionPlan(st);
                    planDjTransitionForNewSong(st, profileId);
                }

                startPlaybackTimer(profileId);
                updateState(profileId, st, true);
                return;
            } else {
                LOGGER.warning("Song with ID " + nextSongId + " not found in database. Removing from queue and trying next (attempt " + (attempt + 1) + ")");
                // nextSongId was invalid, remove it from queue so we don't hit it again
                playbackQueueController.removeFromQueue(st, nextSongId, profileId);
                // the loop continues to the next attempt, advance() will be called again on the updated queue
            }
        }

        LOGGER.severe("Maximum attempts reached while trying to find a valid next song for profile " + profileId);
        stopPlayback(profileId);
    }

    public synchronized void next(Long profileId) {
        next(profileId, null);
    }

    /**
     * Advance to the next song.
     *
     * @param endedSongId the id of the song whose audio element fired 'ended' on
     *                    the client, or null for a genuine manual skip. When a
     *                    song ends naturally the server already advanced on its
     *                    own tick, so a client echo must not advance the queue a
     *                    second time (which skipped the next song). An echo for a
     *                    song the server has NOT yet advanced from is treated as
     *                    the natural end it represents (Repeat ONE / DJ logic).
     */
    public synchronized void next(Long profileId, Long endedSongId) {
        if (endedSongId != null) {
            if (isEchoAdvance(profileId, endedSongId)) {
                LOGGER.info("Ignoring echoed next for ended song " + endedSongId + " (already advanced).");
                return;
            }
            PlaybackState st = getState(profileId);
            if (!endedSongId.equals(st.getCurrentSongId())) {
                LOGGER.info("Ignoring stale next echo for song " + endedSongId + " (no longer current).");
                return;
            }
            handleSongEnded(profileId);
            return;
        }

        // DJ Mode is INDEPENDENT of Smart Shuffle - do NOT disable it on next
        PlaybackState st = getState(profileId);
        clearDjTransitionPlan(st);

        LOGGER.info("Skipped to next song.");
        advanceSong(true, false, profileId);
    }

    public synchronized void previous(Long profileId) {
        // DJ Mode is INDEPENDENT of Smart Shuffle - do NOT disable it on previous
        PlaybackState st = getState(profileId);
        clearDjTransitionPlan(st);

        LOGGER.info("Skipped to previous song.");

        List<Long> cue = st.getCue();
        int cueIndex = st.getCueIndex();
        boolean hasPreviousTrack = false;
        if (cue != null && !cue.isEmpty()) {
            if (cueIndex > 0) {
                hasPreviousTrack = true;
            } else if (st.getRepeatMode() == PlaybackState.RepeatMode.ALL && cue.size() > 1) {
                // Repeat ALL wraps around to the last track in the queue.
                hasPreviousTrack = true;
            }
        }

        // 1. If song has been playing for more than 3 seconds, restart it.
        if (st.getCurrentTime() > 3) {
            st.setCurrentTime(0);
            // A restart is an explicit reposition that other devices must follow
            // (same song id, so the song-change path cannot carry it).
            st.setPositionVersion(st.getPositionVersion() + 1);
            updateState(profileId, st, true);
            return;
        }

        // 2. Go to the previous track in the queue when one exists.
        if (hasPreviousTrack) {
            advanceSong(false, false, profileId);
            return;
        }

        // 3. No previous track in the queue: restart the current track at 0.
        st.setCurrentTime(0);
        st.setPositionVersion(st.getPositionVersion() + 1);
        updateState(profileId, st, true);
    }

    public synchronized void handleTransitionStarted(Long profileId) {
        PlaybackState st = getState(profileId);
        if (Boolean.TRUE.equals(st.getDjTransitionPlanned()) && st.getDjNextSongId() != null) {
            long now = System.currentTimeMillis();
            Long last = lastDjTransitionStartedAt.get(profileId);
            if (last != null && now - last < MIN_DJ_TRANSITION_GAP_MS) {
                LOGGER.warning("Ignoring rapid DJ transition for profile " + profileId
                        + " (" + (now - last) + "ms since the last one)");
                return;
            }
            lastDjTransitionStartedAt.put(profileId, now);

            System.out.println("[DJ] Transition started on frontend, updating server state...");
            
            // Capture old song ID BEFORE overwriting currentSongId
            Long oldSongId = st.getCurrentSongId();
            Long nextSongId = st.getDjNextSongId();
            Double entryTime = st.getDjEntryTime();
            recordAdvanceFrom(profileId, oldSongId);
            
            // Update history for current song
            if (oldSongId != null) {
                Song current = findSong(oldSongId);
                if (current != null) {
                    playbackHistoryService.add(current, profileId);
                    ws.broadcastHistoryUpdate(profileId);
                }
            }
            
            // Advance state immediately to the next song
            Song nextSong = findSong(nextSongId);
            if (nextSong != null) {
                // Advance the queue through the normal path while the OLD song is
                // still current, so repeat modes, the Smart Shuffle source pool
                // (originalCue) and queue refills behave exactly as on a natural
                // song end. Removing the old song by hand here broke Repeat ALL
                // and shrank originalCue until refills fell back to the whole
                // library. The plan is still marked, so advance() keeps
                // djNextSongId instead of re-picking.
                playbackQueueController.advance(st, true, false, false, profileId);
                // The client is already playing nextSongId: the queue must agree
                // even if advance() resolved a different song.
                alignCueToSong(st, nextSongId);

                st.setCurrentSongId(nextSongId);
                st.setArtistName(nextSong.getArtist());
                st.setSongName(nextSong.getTitle());
                st.setDuration(nextSong.getDurationSeconds());
                // The client reports transition-started as soon as the fade
                // STARTS (crossfadeTo accepted it), when the incoming deck is at
                // the entry point. Adding the fade length here put the server
                // clock ahead by the fade; the client's finalize step now reports
                // the deck's real position instead of the entry time.
                st.setCurrentTime(entryTime != null ? entryTime : 0);
                st.setPositionVersion(st.getPositionVersion() + 1);
                st.setPlaying(true);

                clearDjTransitionPlan(st);

                // Plan next DJ transition for the NEW current song (if DJ Mode still active)
                if (Boolean.TRUE.equals(st.getDjModeActive())) {
                    System.out.println("[DJ] Planning next transition for new song: " + nextSong.getTitle());
                    planDjTransitionForNewSong(st, profileId);
                }
                
                updateState(profileId, st, true);
                System.out.println("[DJ] Server state advanced to " + nextSong.getTitle() + " at " + st.getCurrentTime() + "s");
            }
        }
    }

    public synchronized void handleSongEnded(Long profileId) {
        PlaybackState st = getState(profileId);
        
        System.out.println("=== Song Ended (natural) ===");
        System.out.println("  DJ Mode active: " + st.getDjModeActive());
        System.out.println("  DJ Transition planned: " + st.getDjTransitionPlanned());
        System.out.println("  ShuffleMode: " + st.getShuffleMode());
        
        // A natural end means no DJ crossfade happened: the client reports a
        // real transition through handleTransitionStarted, never here (this is
        // the 30 s fallback or a missed trigger). Clear the whole plan,
        // including djEntryTime. Keeping the entry point started the next
        // song mid-track with a hard cut, and in Smart Shuffle block mode the
        // advance below can pick a different song than the one it was planned for.
        // DJ Mode itself stays on; advanceSong re-plans for the next song.
        if (Boolean.TRUE.equals(st.getDjModeActive())) {
            System.out.println("[DJ] Song ended without a DJ crossfade (planned=" + st.getDjTransitionPlanned()
                    + "), starting the next song from the top");
            clearDjTransitionPlan(st);
        }
        
        LOGGER.info("Song ended naturally.");
        advanceSong(true, true, profileId); // Automatic advance due to song end
    }

    public java.util.Set<Long> getPlayingProfileIds() {
        java.util.Set<Long> result = new java.util.HashSet<>();
        for (Long key : new java.util.ArrayList<>(memoryStates.keySet())) {
            PlaybackState state = memoryStates.get(key);
            if (state != null && state.isPlaying()) {
                result.add(key);
            }
        }
        return result;
    }

    /**
     * Read-only copy of the in-memory music states for the activity board.
     * Never call {@link #getState(Long)} from a snapshot: it creates rows and
     * forces playing=false on first load.
     */
    public synchronized java.util.List<java.util.Map<String, Object>> snapshotStates() {
        java.util.List<java.util.Map<String, Object>> out = new java.util.ArrayList<>();
        for (PlaybackState state : new java.util.ArrayList<>(memoryStates.values())) {
            if (state == null) continue;
            java.util.Map<String, Object> m = new java.util.LinkedHashMap<>();
            m.put("profileId", state.getProfileId());
            m.put("currentSongId", state.getCurrentSongId());
            m.put("songName", state.getSongName());
            m.put("artistName", state.getArtistName());
            m.put("duration", state.getDuration());
            m.put("currentTime", state.getCurrentTime());
            m.put("playing", state.isPlaying());
            m.put("volume", state.getVolume());
            m.put("shuffleMode", state.getShuffleMode() != null ? state.getShuffleMode().name() : null);
            m.put("repeatMode", state.getRepeatMode() != null ? state.getRepeatMode().name() : null);
            m.put("djModeActive", state.getDjModeActive());
            m.put("cueSize", state.getCueSize());
            m.put("cueIndex", state.getCueIndex());
            m.put("lastUpdateTime", state.getLastUpdateTime());
            m.put("serverTime", state.getServerTime());
            out.add(m);
        }
        return out;
    }

    /** Boot id stamped on every state, used by the activity snapshot. */
    public static String getServerBootId() {
        return SERVER_BOOT_ID;
    }

    public synchronized void pausePlayback(Long profileId) {
        PlaybackState state = getState(profileId);
        // Remove the isPlaying() check to ensure we always force a stop/pause state
        state.setPlaying(false);
        stopPlaybackTimer(profileId);
        updateState(profileId, state, true);
        LOGGER.info("Playback paused (force).");
    }

    public synchronized void resumePlayback(Long profileId) {
        PlaybackState state = getState(profileId);
        if (state.isPlaying()) return;
        
        // If no song is selected, advance to get one
        if (state.getCurrentSongId() == null) {
            advanceSong(true, false, profileId);
            return;
        }

        state.setPlaying(true);
        startPlaybackTimer(profileId);
        updateState(profileId, state, true);
        LOGGER.info("Playback resumed (direct).");
    }

    public synchronized void togglePlay(Long profileId) {
        LOGGER.info("Playback toggled.");
        System.out.println("Toggle");
        PlaybackState state = getState(profileId);

        // If no song is selected and we want to start playing, trigger 'advance' to get a song
        if (state.getCurrentSongId() == null && !state.isPlaying()) {
            advanceSong(true, false, profileId);
            return; // advanceSong updates state and starts timer
        }

        playbackQueueController.togglePlay(state, profileId);

        if (state.isPlaying()) {
            startPlaybackTimer(profileId);
        } else {
            stopPlaybackTimer(profileId);
        }

        updateState(profileId, state, true);
    }

    /**
     * Directly sets shuffle mode (not a toggle).
     * Used by the frontend to restore Smart Shuffle on page reload.
     */
    public synchronized void setShuffle(Long profileId, PlaybackState.ShuffleMode mode) {
        PlaybackState state = getState(profileId);
        PlaybackState.ShuffleMode currentMode = state.getShuffleMode();
        if (currentMode == null) {
            currentMode = PlaybackState.ShuffleMode.OFF;
        }

        if (currentMode == mode) {
            // Already in the desired mode — still broadcast to ensure client sync
            updateState(profileId, state, true);
            return;
        }

        // Clear any stale DJ transition plan before reorganizing the queue
        clearDjTransitionPlan(state);
        state.setSmartShuffleRetargetPending(false);

        switch (mode) {
            case SHUFFLE:
                playbackQueueController.initShuffle(state, profileId);
                break;
            case SMART_SHUFFLE:
                playbackQueueController.initSmartShuffle(state, profileId);
                break;
            case OFF:
            default:
                playbackQueueController.clearShuffle(state, profileId);
                break;
        }

        state.setShuffleMode(mode);

        // Re-plan DJ transition for the reorganized queue if DJ mode is active
        if (Boolean.TRUE.equals(state.getDjModeActive())) {
            planNextDjTransition(state, profileId);
        }

        LOGGER.info("Shuffle mode set to: " + mode);
        updateState(profileId, state, true);
    }

    /**
     * Cycles through shuffle modes: OFF, SHUFFLE, SMART_SHUFFLE
     */
    public synchronized void toggleShuffle(Long profileId) {
        PlaybackState state = getState(profileId);
        PlaybackState.ShuffleMode currentMode = state.getShuffleMode();
        if (currentMode == null) {
            currentMode = PlaybackState.ShuffleMode.OFF;
        }
        PlaybackState.ShuffleMode newMode;

        // Clear any stale DJ transition plan before reorganizing the queue
        clearDjTransitionPlan(state);
        state.setSmartShuffleRetargetPending(false);

        switch (currentMode) {
            case OFF:
                newMode = PlaybackState.ShuffleMode.SHUFFLE;
                playbackQueueController.initShuffle(state, profileId);
                break;
            case SHUFFLE:
                newMode = PlaybackState.ShuffleMode.SMART_SHUFFLE;
                playbackQueueController.initSmartShuffle(state, profileId);
                break;
            case SMART_SHUFFLE:
            default:
                newMode = PlaybackState.ShuffleMode.OFF;
                playbackQueueController.clearShuffle(state, profileId);
                break;
        }

        state.setShuffleMode(newMode);

        // Re-plan DJ transition for the reorganized queue if DJ mode is active
        if (Boolean.TRUE.equals(state.getDjModeActive())) {
            planNextDjTransition(state, profileId);
        }

        LOGGER.info("Shuffle mode set to: " + newMode);
        updateState(profileId, state, true);
    }

    /**
     * Sets DJ Mode to a specific state (not a toggle).
     * Used by the frontend to restore DJ Mode on page reload without toggling.
     */
    public synchronized void setDjMode(Long profileId, boolean active) {
        PlaybackState state = getState(profileId);
        boolean wasActive = Boolean.TRUE.equals(state.getDjModeActive());
        
        if (wasActive == active) {
            // Already in the desired state, no change needed - but still broadcast
            // to ensure client is in sync
            updateState(profileId, state, true);
            return;
        }
        
        state.setDjModeActive(active);
        
        if (active) {
            // Activate DJ Mode
            state.setOriginalCrossfadeDuration(state.getCrossfadeDuration());
            if (state.getCrossfadeDuration() == null || state.getCrossfadeDuration() == 0) {
                state.setCrossfadeDuration(8);
            }
            planNextDjTransition(state, profileId);
            LOGGER.info("DJ Mode activated (set)");
        } else {
            // Deactivate DJ Mode
            Integer originalCrossfade = state.getOriginalCrossfadeDuration();
            state.setCrossfadeDuration(originalCrossfade != null ? originalCrossfade : 0);
            state.setOriginalCrossfadeDuration(0);
            clearDjTransitionPlan(state);
            LOGGER.info("DJ Mode deactivated (set)");
        }
        
        // Force-persist immediately (don't rely on throttled maybePersist)
        playbackPersistenceController.persist(profileId, state, true);
        updateState(profileId, state, true);
    }

    /**
     * Toggles DJ Mode independently of shuffle mode.
     */
    public synchronized void toggleDjMode(Long profileId) {
        PlaybackState state = getState(profileId);
        boolean wasActive = Boolean.TRUE.equals(state.getDjModeActive());
        boolean newActive = !wasActive;
        
        state.setDjModeActive(newActive);
        
        if (newActive) {
            // Activate DJ Mode
            state.setOriginalCrossfadeDuration(state.getCrossfadeDuration());
            if (state.getCrossfadeDuration() == null || state.getCrossfadeDuration() == 0) {
                state.setCrossfadeDuration(8);
            }
            // Plan transition for current song
            planNextDjTransition(state, profileId);
            LOGGER.info("DJ Mode activated manually");
        } else {
            // Deactivate DJ Mode
            Integer originalCrossfade = state.getOriginalCrossfadeDuration();
            state.setCrossfadeDuration(originalCrossfade != null ? originalCrossfade : 0);
            state.setOriginalCrossfadeDuration(0);
            clearDjTransitionPlan(state);
            LOGGER.info("DJ Mode deactivated manually");
        }
        
        // Force-persist immediately - DJ mode must survive page reloads
        playbackPersistenceController.persist(profileId, state, true);
        updateState(profileId, state, true);
    }

    public synchronized DjSettingsDTO getDjSettings(Long profileId) {
        PlaybackState st = getState(profileId);
        DjSettingsDTO dto = new DjSettingsDTO();
        dto.setGenrePool(st.getDjGenrePool() != null ? new ArrayList<>(st.getDjGenrePool()) : new ArrayList<>());
        dto.setSongsPerGenre(st.getDjSongsPerGenre() != null ? st.getDjSongsPerGenre() : 0);
        dto.setCrossfade(st.getDjCrossfadeOverride() != null ? st.getDjCrossfadeOverride() : -1);
        dto.setStrictness(st.getDjStrictness() != null ? st.getDjStrictness() : "MEDIUM");
        dto.setBpmMin(st.getDjBpmMin() != null ? st.getDjBpmMin() : 0);
        dto.setBpmMax(st.getDjBpmMax() != null ? st.getDjBpmMax() : 0);
        dto.setMaxConsecutiveByArtist(st.getDjMaxConsecutiveByArtist() != null ? st.getDjMaxConsecutiveByArtist() : 0);
        dto.setSkipsBeforeGenreChange(st.getDjSkipsBeforeGenreChange() != null ? st.getDjSkipsBeforeGenreChange() : 1);
        dto.setYearMin(st.getDjYearMin() != null ? st.getDjYearMin() : 0);
        dto.setYearMax(st.getDjYearMax() != null ? st.getDjYearMax() : 0);
        dto.setEnabled(Boolean.TRUE.equals(st.getDjModeActive()));
        return dto;
    }

    public synchronized void saveDjSettings(Long profileId, DjSettingsDTO dto) {
        if (dto == null) {
            return;
        }
        PlaybackState st = getState(profileId);
        List<String> oldGenrePool = st.getDjGenrePool() != null ? new ArrayList<>(st.getDjGenrePool()) : new ArrayList<>();
        Integer oldSongsPerGenre = st.getDjSongsPerGenre();
        Integer oldBpmMin = st.getDjBpmMin();
        Integer oldBpmMax = st.getDjBpmMax();
        Integer oldMaxConsecutiveByArtist = st.getDjMaxConsecutiveByArtist();
        Integer oldSkipsBeforeGenreChange = st.getDjSkipsBeforeGenreChange();
        Integer oldYearMin = st.getDjYearMin();
        Integer oldYearMax = st.getDjYearMax();
        st.setDjGenrePool(dto.getGenrePool() != null ? new ArrayList<>(dto.getGenrePool()) : new ArrayList<>());
        int songsPerGenre = dto.getSongsPerGenre() != null ? dto.getSongsPerGenre() : 0;
        st.setDjSongsPerGenre(Math.max(0, Math.min(10, songsPerGenre)));
        int crossfade = dto.getCrossfade() != null ? dto.getCrossfade() : -1;
        st.setDjCrossfadeOverride(Math.max(-1, Math.min(6, crossfade)));
        String strictness = dto.getStrictness() != null ? dto.getStrictness().toUpperCase() : "MEDIUM";
        if (!"LOW".equals(strictness) && !"MEDIUM".equals(strictness) && !"HIGH".equals(strictness)) {
            strictness = "MEDIUM";
        }
        st.setDjStrictness(strictness);
        int bpmMin = dto.getBpmMin() != null ? Math.max(0, dto.getBpmMin()) : 0;
        int bpmMax = dto.getBpmMax() != null ? Math.max(0, dto.getBpmMax()) : 0;
        if (bpmMin > bpmMax && bpmMax > 0) {
            bpmMax = bpmMin;
        }
        st.setDjBpmMin(bpmMin);
        st.setDjBpmMax(bpmMax);
        int maxConsecutiveByArtist = dto.getMaxConsecutiveByArtist() != null ? dto.getMaxConsecutiveByArtist() : 0;
        st.setDjMaxConsecutiveByArtist(Math.max(0, Math.min(10, maxConsecutiveByArtist)));
        int skipsBeforeGenreChange = dto.getSkipsBeforeGenreChange() != null ? dto.getSkipsBeforeGenreChange() : 1;
        st.setDjSkipsBeforeGenreChange(Math.max(0, Math.min(10, skipsBeforeGenreChange)));
        int yearMin = dto.getYearMin() != null ? Math.max(0, dto.getYearMin()) : 0;
        int yearMax = dto.getYearMax() != null ? Math.max(0, dto.getYearMax()) : 0;
        if (yearMin > yearMax && yearMax > 0) {
            yearMax = yearMin;
        }
        st.setDjYearMin(yearMin);
        st.setDjYearMax(yearMax);

        // Force-persist immediately so settings survive reloads
        playbackPersistenceController.persist(profileId, st, true);

        // Selection settings (genre pool, songsPerGenre, BPM/year bounds, artist
        // cap) belong to Smart Shuffle: only rebuild when it is actually on.
        // DJ Mode owns only the transition, so re-plan it if DJ is active.
        boolean poolChanged = !oldGenrePool.equals(st.getDjGenrePool());
        boolean songsPerGenreChanged = !java.util.Objects.equals(oldSongsPerGenre, st.getDjSongsPerGenre());
        boolean bpmBoundsChanged = !java.util.Objects.equals(oldBpmMin, st.getDjBpmMin())
                || !java.util.Objects.equals(oldBpmMax, st.getDjBpmMax());
        boolean maxConsecutiveByArtistChanged = !java.util.Objects.equals(oldMaxConsecutiveByArtist, st.getDjMaxConsecutiveByArtist());
        boolean yearBoundsChanged = !java.util.Objects.equals(oldYearMin, st.getDjYearMin())
                || !java.util.Objects.equals(oldYearMax, st.getDjYearMax());
        boolean skipsThresholdChanged = !java.util.Objects.equals(oldSkipsBeforeGenreChange, st.getDjSkipsBeforeGenreChange());
        boolean selectionChanged = poolChanged || songsPerGenreChanged || bpmBoundsChanged
                || maxConsecutiveByArtistChanged || yearBoundsChanged;
        if (st.getShuffleMode() == PlaybackState.ShuffleMode.SMART_SHUFFLE && selectionChanged) {
            playbackQueueController.initSmartShuffle(st, profileId);
        }
        if (Boolean.TRUE.equals(st.getDjModeActive())) {
            clearDjTransitionPlan(st);
            planNextDjTransition(st, profileId);
        }
        if (skipsThresholdChanged) {
            st.setDjGenreSkipCount(0);
        }

        updateState(profileId, st, true);
    }

    /**
     * Cycles through repeat modes: OFF, ONE, ALL.
     */
    public synchronized void toggleRepeat(Long profileId) {
        PlaybackState state = getState(profileId);
        playbackQueueController.toggleRepeat(state, profileId);
        LOGGER.info("Repeat mode toggled to: " + state.getRepeatMode());
        updateState(profileId, state, true);
    }

    /**
     * Sets the repeat mode explicitly (not a toggle).
     * Used by the frontend to keep its repeat state in sync with the server.
     */
    public synchronized void setRepeat(Long profileId, PlaybackState.RepeatMode mode) {
        if (mode == null) {
            mode = PlaybackState.RepeatMode.OFF;
        }
        PlaybackState state = getState(profileId);
        playbackQueueController.setRepeat(state, mode, profileId);
        LOGGER.info("Repeat mode set to: " + mode);
        updateState(profileId, state, true);
    }

    /**
     * Sets the playback volume (0.0 - 1.0) and persists state
     */
    public synchronized void changeVolume(float level, Long profileId) {
        // Normalize volume to [0.0, 1.0]
        if (level < 0f || Float.isNaN(level)) {
            level = 0f;
        } else if (level > 1f) {
            level = 1f;
        }
        PlaybackState st = getState(profileId);
        playbackQueueController.changeVolume(st, level, profileId);
        updateState(profileId, st, true);
    }

    /**
     * Sets the playback position in seconds and persists state
     */
    public synchronized void setSeconds(double seconds, Long profileId) {
        System.out.println("[PlaybackController] setSeconds called with: " + seconds + " for profile: " + profileId);
        PlaybackState st = getState(profileId);
        synchronized (st) {
            playbackQueueController.setSeconds(st, seconds, profileId);
            st.setPositionVersion(st.getPositionVersion() + 1);
            
            // Clear and re-plan DJ transition on seek to align with new position
            if (Boolean.TRUE.equals(st.getDjModeActive())) {
                clearDjTransitionPlan(st);
                planNextDjTransition(st, profileId);
            }
        }
        System.out.println("[PlaybackController] PlaybackState currentTime after setSeconds for profile " + profileId + ": " + st.getCurrentTime());
        updateState(profileId, st, true);
    }

    /**
     * Sets the crossfade duration in seconds
     */
    public synchronized void setCrossfadeDuration(int seconds, Long profileId) {
        PlaybackState st = getState(profileId);
        st.setCrossfadeDuration(Math.max(0, Math.min(10, seconds)));
        updateState(profileId, st, true);
    }

    /**
     * Gets the crossfade duration in seconds
     */
    public synchronized int getCrossfadeDuration(Long profileId) {
        PlaybackState st = getState(profileId);
        return st.getCrossfadeDuration();
    }

    /**
     * Returns the currently playing song, or null if none
     */
    public synchronized Song getCurrentSong(Long profileId) {
        PlaybackState st = getState(profileId);
        Long currentId = st.getCurrentSongId();
        if (currentId != null) {
            return findSong(currentId);
        }
        // If no currentId, fallback to first song in cue or playlist
        List<Long> cue = st.getCue();
        if (cue != null && !cue.isEmpty()) {
            return findSong(cue.get(0));
        }
        List<Song> allSongs = getSongs();
        return allSongs.isEmpty() ? null : allSongs.get(0);
    }

    public synchronized Models.DTOs.QueueSongView getCurrentSongView(Long profileId) {
        PlaybackState st = getState(profileId);
        Long currentId = st.getCurrentSongId();
        if (currentId == null) {
            List<Long> cue = st.getCue();
            if (cue != null && !cue.isEmpty()) {
                currentId = cue.get(0);
            }
        }
        if (currentId == null) {
            return null;
        }
        var views = songService.findQueuePageView(List.of(currentId), null, 0, 1);
        return views.isEmpty() ? null : views.get(0);
    }

    /**
     * Returns the previous song in the queue, or null if none.
     */
    public synchronized Song getPreviousSong(Long profileId) {
        PlaybackState st = getState(profileId);
        List<Long> cue = st.getCue();
        int cueIndex = st.getCueIndex();

        if (cue == null || cue.isEmpty() || cueIndex <= 0) {
            // If no previous song in queue, try to get from history
            PlaybackHistory lastPlayed = PlaybackHistory.find("profileId = ?1 order by playedAt DESC", profileId).firstResult();
            if (lastPlayed != null && lastPlayed.song != null) {
                return lastPlayed.song;
            }
            return null; // No previous song in queue or history
        }
        Long prevSongId = cue.get(cueIndex - 1);
        return findSong(prevSongId);
    }

    /**
     * Returns the next song in the queue, or null if none.
     */
    public synchronized Song getNextSong(Long profileId) {
        PlaybackState st = getState(profileId);
        List<Long> cue = st.getCue();
        int cueIndex = st.getCueIndex();

        if (cue == null || cue.isEmpty() || cueIndex >= cue.size() - 1) {
            return null; // No next song
        }
        Long nextSongId = cue.get(cueIndex + 1);
        return findSong(nextSongId);
    }

    // -----------------------------
// Queue management helpers
// -----------------------------
    /**
     * Adds one or more songs to the current queue. If `playNext` is true, songs
     * are inserted after the current index. Otherwise, appended to the end.
     */
    public synchronized void addToQueue(List<Long> songIds, boolean playNext, Long profileId) {
        if (songIds == null || songIds.isEmpty()) {
            return;
        }

        PlaybackState st = getState(profileId);
        playbackQueueController.addToQueue(st, songIds, playNext, profileId);
        updateState(profileId, st, true);
    }

    /**
     * Removes a specific song from the queue. If it's currently playing, moves
     * to next or stops.
     */
    public synchronized void removeFromQueue(Long songId, Long profileId) {
        PlaybackState st = getState(profileId);
        playbackQueueController.removeFromQueue(st, songId, profileId);
        updateState(profileId, st, true);
    }

    /**
     * Clears the entire queue and stops playback.
     */
    public synchronized void clearQueue(Long profileId) {
        PlaybackState st = getState(profileId);
        playbackQueueController.clear(st, profileId);
        stopPlaybackTimer(profileId);
        updateState(profileId, st, true);
    }

    /**
     * Moves a song within the queue (drag-and-drop style reordering).
     */
    public synchronized void moveInQueue(int fromIndex, int toIndex, Long profileId) {
        PlaybackState st = getState(profileId);
        playbackQueueController.moveInQueue(st, fromIndex, toIndex, profileId);
        updateState(profileId, st, true);
    }

    /**
     * Adds all songs from a playlist to the queue.
     *
     * @param playlist the playlist whose songs to add
     * @param playNext if true, insert after current song; else append at end
     */
    public synchronized void addPlaylistToQueue(Playlist playlist, boolean playNext, Long profileId) {
        if (playlist == null) {
            return;
        }
        // Re-fetch playlist with songs to avoid LazyInitializationException
        Playlist fullPlaylist = findPlaylistWithSongs(playlist.id);

        if (fullPlaylist == null || fullPlaylist.getSongs() == null || fullPlaylist.getSongs().isEmpty()) {
            return;
        }
        List<Long> songIds = fullPlaylist.getSongs().stream()
                .map(s -> s.id)
                .toList();
        addToQueue(songIds, playNext, profileId);
    }

    public synchronized List<Song> getQueue(Long profileId) {
        PlaybackState st = getState(profileId);
        List<Long> cueIds = st.getCue();
        if (cueIds == null) {
            return new ArrayList<>();
        }
        return cueIds.stream()
                .map(this::findSong)
                .filter(java.util.Objects::nonNull)
                .collect(Collectors.toList());
    }

    public synchronized List<Models.DTOs.QueueSongView> getQueueView(Long profileId) {
        PlaybackState st = getState(profileId);
        List<Long> cueIds = st.getCue();
        if (cueIds == null || cueIds.isEmpty()) {
            return java.util.Collections.emptyList();
        }
        return songService.findQueuePageView(cueIds, null, 0, cueIds.size());
    }

    public record PaginatedQueue(List<Song> songs, int totalSize) {

    }

    public record PaginatedQueueView(List<Models.DTOs.QueueSongView> songs, int totalSize) {

    }

    public PaginatedQueueView getQueuePageView(int page, int limit, Long profileId, String search) {
        PlaybackState st = getState(profileId);
        List<Long> cueIds;
        synchronized(st) {
            cueIds = new ArrayList<>(st.getCue());
        }

        if (cueIds.isEmpty()) {
            return new PaginatedQueueView(new ArrayList<>(), 0);
        }

        // With search: filter and paginate in the DB to avoid OOM on large queues
        if (search != null && !search.isBlank()) {
            long totalSize = songService.countByIdsWithSearch(cueIds, search);
            int fromIndex = (page - 1) * limit;
            if (fromIndex >= totalSize) {
                return new PaginatedQueueView(new ArrayList<>(), (int) totalSize);
            }
            List<Models.DTOs.QueueSongView> pageViews = songService.findQueuePageView(cueIds, search, fromIndex, limit);
            return new PaginatedQueueView(pageViews, (int) totalSize);
        }

        int totalSize = cueIds.size();
        int fromIndex = (page - 1) * limit;
        if (fromIndex >= totalSize) {
            return new PaginatedQueueView(new ArrayList<>(), totalSize);
        }
        int toIndex = Math.min(fromIndex + limit, totalSize);
        List<Long> pageOfIds = cueIds.subList(fromIndex, toIndex);

        List<Models.DTOs.QueueSongView> pageViews = songService.findQueuePageView(pageOfIds, null, 0, pageOfIds.size());
        return new PaginatedQueueView(pageViews, totalSize);
    }

    public PaginatedQueue getQueuePage(int page, int limit, Long profileId) {
        return getQueuePage(page, limit, profileId, "");
    }

    public PaginatedQueue getQueuePage(int page, int limit, Long profileId, String search) {
        PlaybackState st = getState(profileId);
        List<Long> cueIds;
        synchronized(st) {
            cueIds = new ArrayList<>(st.getCue());
        }
        
        if (cueIds.isEmpty()) {
            return new PaginatedQueue(new ArrayList<>(), 0);
        }

        // With search: filter and paginate in the DB to avoid OOM on large queues
        if (search != null && !search.isBlank()) {
            long totalSize = songService.countByIdsWithSearch(cueIds, search);
            int fromIndex = (page - 1) * limit;
            if (fromIndex >= totalSize) {
                return new PaginatedQueue(new ArrayList<>(), (int) totalSize);
            }
            List<Song> songs = songService.findByIdsWithSearch(cueIds, search, fromIndex, limit);
            return new PaginatedQueue(songs, (int) totalSize);
        }

        int totalSize = cueIds.size();
        int fromIndex = (page - 1) * limit;
        int toIndex = Math.min(fromIndex + limit, totalSize);

        if (fromIndex >= totalSize) {
            return new PaginatedQueue(new ArrayList<>(), totalSize);
        }

        List<Long> pageOfIds = cueIds.subList(fromIndex, toIndex);
        List<Song> songs = songService.findByIds(pageOfIds);
        return new PaginatedQueue(songs, totalSize);
    }

    /**
     * Replaces the queue with an explicit list and starts at {@code startSongId}.
     * Clients that own their list (mobile library/playlist "play") use this so
     * the server's Smart Shuffle order and DJ planning operate on the same songs.
     */
    /**
     * Replaces the queue with an explicit list and starts playback.
     *
     * This is the single entry point for "play these songs" (library, playlist
     * and genre-group play buttons all route here). It honours the active
     * shuffle mode - the previous clear/add/select sequence did not, which is
     * why "Play All" always started at track 1 and played the playlist in order
     * even with SHUFFLE / SMART_SHUFFLE enabled. Shuffle randomness only ever
     * came from initShuffle(), and that ran only when the mode *changed*.
     *
     * @param songIds     source list (playlist / library / genre group)
     * @param startSongId explicit start track, or null to let the mode choose
     *                    (shuffle modes start on a random / curated track)
     */
    public synchronized void replaceQueue(List<Long> songIds, Long startSongId, Long profileId) {
        if (songIds == null || songIds.isEmpty()) {
            return;
        }
        List<Long> ids = new ArrayList<>(new java.util.LinkedHashSet<>(songIds));
        PlaybackState st = getState(profileId);
        // Remember what was playing: replacing the queue must still record it in
        // history (the old clear/select path did that through selectSong()).
        Long previousSongId = st.getCurrentSongId();
        clearDjTransitionPlan(st);
        // The explicit list is now the source of truth. A stale currentPlaylistId
        // (set by the old playlist flow and persisted with the state) makes
        // ensureQueueWindow() skip every refill, so a long Repeat-ALL or
        // Smart-Shuffle queue stopped at the end of its window instead of
        // refilling from originalCue.
        st.setCurrentPlaylistId(null);

        PlaybackState.ShuffleMode mode = st.getShuffleMode() != null
                ? st.getShuffleMode() : PlaybackState.ShuffleMode.OFF;
        Long requested = (startSongId != null && ids.contains(startSongId)) ? startSongId : null;

        // Build the source pool first: initShuffle/initSmartShuffle use the cue
        // (and originalCue) as their input.
        st.setCue(new ArrayList<>(ids));
        st.setOriginalCue(new ArrayList<>(ids));
        st.setCueIndex(-1);
        st.setCurrentSongId(null);
        st.setCurrentTime(0);
        st.setPlaying(false);

        if (mode == PlaybackState.ShuffleMode.SHUFFLE) {
            // A requested start stays at the top and the rest is shuffled;
            // without one the whole list is shuffled and its head starts.
            if (requested != null) {
                st.setCurrentSongId(requested);
            }
            playbackQueueController.initShuffle(st, profileId);
        } else if (mode == PlaybackState.ShuffleMode.SMART_SHUFFLE) {
            if (requested != null) {
                st.setCurrentSongId(requested);
            }
            playbackQueueController.initSmartShuffle(st, profileId);
        }

        List<Long> cue = st.getCue();
        Long target;
        if (requested != null) {
            target = requested;
        } else if (mode != PlaybackState.ShuffleMode.OFF && cue != null && !cue.isEmpty()) {
            target = cue.get(0);   // shuffled / genre-rotated head
        } else {
            target = ids.get(0);
        }

        Song song = findSong(target);
        if (previousSongId != null && !previousSongId.equals(target)) {
            Song previousSong = findSong(previousSongId);
            if (previousSong != null) {
                playbackHistoryService.add(previousSong, profileId);
                if (ws != null) {
                    ws.broadcastHistoryUpdate(profileId);
                }
            }
        }
        st.setCurrentSongId(target);
        st.setCueIndex(cue != null ? cue.indexOf(target) : -1);
        st.setSongName(song != null ? song.getTitle() : "Unknown Title");
        st.setArtistName(song != null ? song.getArtist() : "Unknown Artist");
        st.setDuration(song != null ? song.getDurationSeconds() : 0);
        st.setCurrentTime(0);
        st.setPlaying(true);
        st.setLastSongs(new ArrayList<>());
        // A manual start inside a Smart Shuffle queue wants the NEXT pick
        // re-targeted around it; a freshly built smart queue does not.
        if (mode == PlaybackState.ShuffleMode.SMART_SHUFFLE && requested != null) {
            st.setSmartShuffleRetargetPending(true);
        }
        if (song != null) {
            playbackQueueController.songSelected(song.id, profileId);
        }
        if (Boolean.TRUE.equals(st.getDjModeActive())) {
            planNextDjTransition(st, profileId);
        }
        startPlaybackTimer(profileId);
        updateState(profileId, st, true);
    }

    /** Inserts a song in the play-next slot without replacing the queue. */
    public synchronized void addNextToQueue(Long songId, Long profileId) {
        if (songId == null) {
            return;
        }
        PlaybackState st = getState(profileId);
        playbackQueueController.addToQueue(st, List.of(songId), true, profileId);
        updateState(profileId, st, true);
    }

    public synchronized void skipToQueueIndex(int index, Long profileId) {
        LOGGER.info("skipToQueueIndex called with index: " + index + " for profile: " + profileId);
        PlaybackState st = getState(profileId);
        List<Long> cue = st.getCue();
        if (cue == null || cue.isEmpty() || index < 0 || index >= cue.size()) {
            LOGGER.warning("skipToQueueIndex: index " + index + " is outside the queue ("
                    + (cue == null ? 0 : cue.size()) + " entries)");
            return;
        }
        LOGGER.info("skipToQueueIndex: Original cue for profile " + profileId + ": " + st.getCue());
        playbackQueueController.skipToQueueIndex(st, index, profileId);

        Long songId = st.getCurrentSongId();
        LOGGER.info("skipToQueueIndex: Setting current songId to: " + songId + " for profile: " + profileId);
        Song newSong = findSong(songId);
        LOGGER.info("skipToQueueIndex: Found song for ID " + songId + " for profile " + profileId + ": " + (newSong != null ? newSong.getTitle() : "null"));
        st.setArtistName(newSong != null ? newSong.getArtist() : "Unknown Artist");
        st.setSongName(newSong != null ? newSong.getTitle() : "Unknown Title");
        st.setDuration(newSong != null ? newSong.getDurationSeconds() : 0);

        // A jump makes the previous DJ plan meaningless: its exit/entry times
        // belong to the song we skipped away from, and the client keeps
        // monitoring a plan whose flags never changed. Clear it, re-plan for the
        // new song when DJ Mode is on, and make sure the server clock runs (a
        // skip while paused used to leave playing=true with no timer).
        clearDjTransitionPlan(st);
        if (Boolean.TRUE.equals(st.getDjModeActive()) && songId != null) {
            if (st.getCrossfadeDuration() == null || st.getCrossfadeDuration() == 0) {
                st.setCrossfadeDuration(8);
            }
            planDjTransitionForNewSong(st, profileId);
        }
        if (st.isPlaying()) {
            startPlaybackTimer(profileId);
        }

        updateState(profileId, st, true);
    }

    public synchronized void removeFromQueue(int index, Long profileId) {
        PlaybackState st = getState(profileId);
        List<Long> cue = st.getCue();
        if (cue == null || cue.isEmpty() || index < 0 || index >= cue.size()) {
            return;
        }
        Long songIdToRemove = cue.get(index);
        Long previousSongId = st.getCurrentSongId();
        boolean planReferencesRemoved = java.util.Objects.equals(songIdToRemove, st.getDjNextSongId());

        playbackQueueController.removeFromQueue(st, songIdToRemove, profileId);

        boolean currentChanged = !java.util.Objects.equals(previousSongId, st.getCurrentSongId());
        if (currentChanged || planReferencesRemoved) {
            // The plan described the old current song or a song that just left
            // the queue; either way it must not fire.
            clearDjTransitionPlan(st);
            if (Boolean.TRUE.equals(st.getDjModeActive()) && st.getCurrentSongId() != null) {
                planDjTransitionForNewSong(st, profileId);
            }
        }
        if (currentChanged) {
            if (st.isPlaying()) {
                startPlaybackTimer(profileId);
            } else {
                stopPlaybackTimer(profileId);
            }
        }
        updateState(profileId, st, true);
    }

    public List<PlaybackHistory> getHistory(int page, int pageSize, Long profileId) {
        return playbackHistoryService.getHistory(page, pageSize, profileId);
    }

    public void toggleSongInPlaylist(Long playlistId, Long songId, Long profileId) {
        //TODO should remove the song from a playlist or add it via playlistController -> service
    }

    /**
     * Called by AnalysisWorker after a song finishes analysis.
     * Re-plans the DJ transition for any active DJ mode profile that has
     * this song as the planned next song (djNextSongId).
     * This enables event-driven re-planning when analysis completes asynchronously.
     */
    public synchronized void replanDjTransitionsForAnalyzedSong(Long songId) {
        for (Long profileId : memoryStates.keySet()) {
            PlaybackState st = memoryStates.get(profileId);
            if (st != null && Boolean.TRUE.equals(st.getDjModeActive()) && songId.equals(st.getDjNextSongId())) {
                System.out.println("[DJ] Song " + songId + " just analyzed, re-planning transition for profile " + profileId);
                planNextDjTransition(st, profileId);
            }
        }
    }

    /**
     * Plan the next DJ Mode transition for the current song.
     * Called after advanceSong when DJ Mode is active. DJ only mixes the song
     * that Smart Shuffle (or the user's queue) already placed next.
     */
    /**
     * A new song just started under DJ Mode: let Smart Shuffle choose the
     * following song first, then plan the mix into it. Only for song starts;
     * re-plans (analysis finished, settings changed) must keep the queued song.
     */
    private void planDjTransitionForNewSong(PlaybackState st, Long profileId) {
        if (!Boolean.TRUE.equals(st.getDjModeActive())) {
            return;
        }
        if (st.getRepeatMode() != PlaybackState.RepeatMode.ONE) {
            playbackQueueController.prepareSmartNextForDj(st, profileId);
        }
        planNextDjTransition(st, profileId);
    }

    /**
     * Point the queue at the song the client is already playing after a DJ
     * transition: use its existing slot, or insert it at the current position.
     */
    static void alignCueToSong(PlaybackState st, Long songId) {
        if (songId == null) {
            return;
        }
        List<Long> cue = st.getCue();
        if (cue == null) {
            cue = new ArrayList<>();
            st.setCue(cue);
        }
        int idx = cue.indexOf(songId);
        if (idx == -1) {
            idx = Math.max(0, Math.min(st.getCueIndex(), cue.size()));
            cue.add(idx, songId);
        }
        st.setCueIndex(idx);
    }

    private void planNextDjTransition(PlaybackState st, Long profileId) {
        // DJ Mode is INDEPENDENT of Smart Shuffle - plan transition if DJ Mode is active
        if (!Boolean.TRUE.equals(st.getDjModeActive())) {
            System.out.println("[DJ] planNextDjTransition: DJ Mode not active, skipping");
            return;
        }
        // Repeat ONE replays the current song; a mix into the next one would
        // silently ignore it.
        if (st.getRepeatMode() == PlaybackState.RepeatMode.ONE) {
            clearDjTransitionPlan(st);
            return;
        }

        // The next song is whatever is already queued; DJ never searches or
        // repositions songs any more.
        List<Long> cue = st.getCue();
        int cueIndex = st.getCueIndex();
        if (cue == null || cueIndex < 0 || cueIndex >= cue.size() - 1) {
            System.out.println("[DJ] planNextDjTransition: No next song in queue (cueIndex=" + cueIndex + ", size=" + (cue != null ? cue.size() : 0) + ")");
            clearDjTransitionPlan(st);
            return;
        }

        Long nextSongId = cue.get(cueIndex + 1);
        Song currentSong = findSong(st.getCurrentSongId());
        Song nextSong = findSong(nextSongId);

        if (currentSong == null || nextSong == null) {
            System.out.println("[DJ] planNextDjTransition: Song not found (current=" + currentSong + ", next=" + nextSong + ")");
            clearDjTransitionPlan(st);
            return;
        }

        boolean currentAnalyzed = audioAnalysisService.isAnalyzed(currentSong.id);
        boolean nextAnalyzed = audioAnalysisService.isAnalyzed(nextSongId);
        System.out.println("[DJ] planNextDjTransition: '" + currentSong.getTitle() + "' → '" + nextSong.getTitle() + "'");
        System.out.println("[DJ]   Current analyzed: " + currentAnalyzed + ", Next analyzed: " + nextAnalyzed);

        // STEP 3: Pre-analyze the next song if needed (triggers async analysis)
        if (!nextAnalyzed) {
            audioAnalysisService.ensureUpcomingSongsAnalyzed(cue.subList(cueIndex, cue.size()), 3);
        }

        if (!currentAnalyzed || !nextAnalyzed) {
            System.out.println("[DJ] planNextDjTransition: Songs not yet analyzed, keeping transition unplanned");
            // Keep djNextSongId so replanDjTransitionsForAnalyzedSong can find it
            // when async analysis completes. Clear only the calculated transition fields.
            if (st.getDjNextSongId() == null) {
                st.setDjNextSongId(nextSongId);
            }
            st.setDjEntryTime(null);
            st.setDjExitTime(null);
            st.setDjTransitionPlanned(null);
            st.setDjTransitionConfidence(null);
            st.setDjTransitionCrossfade(null);
            st.setDjTransitionRate(null);
            st.setDjTransitionReason(null);
            return;
        }

        int crossfadeSeconds = st.getCrossfadeDuration() != null ? st.getCrossfadeDuration() : 8;
        DjTransition transition = djTransitionService.calculateTransition(currentSong, nextSong, crossfadeSeconds,
                st.getDjCrossfadeOverride(), st.getDjStrictness());

        if (transition != null) {
            double latestUsefulExit = currentSong.getDurationSeconds()
                    - transition.getCrossfadeSeconds() - 0.25;
            if (st.getCurrentTime() >= latestUsefulExit
                    || transition.getExitTime() <= st.getCurrentTime()) {
                System.out.println("[DJ] Transition arrived too late; using normal end-of-song playback");
                clearDjTransitionPlan(st);
                return;
            }
            st.setDjNextSongId(nextSongId);
            st.setDjEntryTime(transition.getEntryTime());
            // Clamp exit so a transition planned mid-song (currentTime already past
            // the natural exit point) always keeps its full 10s frontend-response
            // window; otherwise processPlaybackTick's safeguard fires on the very
            // next tick and the user gets an instant skip instead of a crossfade.
            // The floor must be in the FUTURE (currentTime + 1s), not the past
            // (currentTime - crossfade), or a seek past the natural exit would set
            // djExitTime in the past and trigger an immediate advance.
            double exitFloor = st.getCurrentTime() + 1.0;
            st.setDjExitTime(Math.max(transition.getExitTime(), exitFloor));
            st.setDjTransitionPlanned(true);
            st.setDjTransitionConfidence(transition.getConfidence());
            st.setDjTransitionCrossfade(transition.getCrossfadeSeconds());
            st.setDjTransitionRate(transition.getRate());
            st.setDjTransitionReason(transition.getReason());
            System.out.println("[DJ] === TRANSITION PLANNED ===");
            System.out.println("[DJ]   Exit: " + currentSong.getTitle() + " at " + transition.getExitTime() + "s");
            System.out.println("[DJ]   Entry: " + nextSong.getTitle() + " at " + transition.getEntryTime() + "s");
            System.out.println("[DJ]   Crossfade: " + transition.getCrossfadeSeconds() + "s, Confidence: " + transition.getConfidence());
            System.out.println("[DJ]   Reason: " + transition.getReason());
            LOGGER.info(String.format("DJ Mode: Planned transition to '%s' at exit=%.1fs, entry=%.1fs, fade=%ds (confidence=%.2f)",
                    nextSong.getTitle(), transition.getExitTime(), transition.getEntryTime(),
                    transition.getCrossfadeSeconds(), transition.getConfidence()));
        } else {
            // Do NOT call clearDjTransitionPlan - it would null djNextSongId
            // Instead, keep djNextSongId and reset only the transition fields
            st.setDjNextSongId(nextSongId);
            st.setDjEntryTime(null);
            st.setDjExitTime(null);
            st.setDjTransitionPlanned(false);
            st.setDjTransitionConfidence(null);
            st.setDjTransitionCrossfade(null);
            st.setDjTransitionRate(null);
            st.setDjTransitionReason("No beat-aligned transition available");
            System.out.println("[DJ] planNextDjTransition: Could not calculate transition");
            LOGGER.fine("DJ Mode: Could not calculate transition, using normal playback");
        }
    }

}
