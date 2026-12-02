package Models.Music;

import com.fasterxml.jackson.annotation.JsonIgnore;
import com.fasterxml.jackson.annotation.JsonIgnoreProperties;
import com.fasterxml.jackson.annotation.JsonProperty;
import jakarta.persistence.Transient;
import io.quarkus.hibernate.orm.panache.PanacheEntity;
import jakarta.persistence.ElementCollection;
import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.EnumType;
import jakarta.persistence.Enumerated;
import jakarta.persistence.FetchType;
import java.util.ArrayList;
import java.util.List;
import lombok.Data;
import lombok.EqualsAndHashCode;

@Data
@Entity
@JsonIgnoreProperties(ignoreUnknown = true, value = {"cue","originalCue","lastSongs"})
@EqualsAndHashCode(callSuper = false)
public class PlaybackState extends PanacheEntity {

    @Column(name = "profile_id", unique = true)
    private Long profileId;

    private boolean playing;
    private Long currentSongId;
    private Long currentPlaylistId;
    private String songName;
    private String artistName;
    private double currentTime; 
    private long serverTime;
    private double duration;  
    private float volume;
    @Enumerated(EnumType.STRING)
    private ShuffleMode shuffleMode = ShuffleMode.OFF; 
    private long lastUpdateTime;  
     

    @ElementCollection(fetch = FetchType.EAGER)
    private List<Long> cue = new ArrayList<>();

    private int cueIndex;

    @ElementCollection(fetch = FetchType.EAGER)
    private List<Long> lastSongs = new ArrayList<>();

    @ElementCollection(fetch = FetchType.EAGER)
    private List<Long> originalCue = new ArrayList<>();

    // Enhanced Smart Shuffle tracking (transient - not persisted)
    @Transient
    private String lastPlayedAlbum;
    @Transient
    private String lastPlayedArtist;
    @Transient
    private int consecutiveAlbumPlays = 0;
    @Transient
    private int consecutiveArtistPlays = 0;

    /**
     * One-shot request set by a manual song selection: the next advance should
     * re-target Smart Shuffle to the new current song even in mixed mode.
     */
    @JsonIgnore
    @Transient
    private boolean smartShuffleRetargetPending = false;

    @Enumerated(EnumType.STRING)
    private RepeatMode repeatMode = RepeatMode.OFF;

    private Integer crossfadeDuration = 0;

    // DJ Mode state tracking
    private Boolean djModeActive = false;
    private Integer originalCrossfadeDuration = 0;

    // DJ Mode settings (persisted per-profile). @JsonIgnore keeps them out of
    // WebSocket/state-sync payloads â€” read/write only via REST dj-settings endpoints.
    @JsonIgnore
    @ElementCollection(fetch = FetchType.EAGER)
    private List<String> djGenrePool = new ArrayList<>();
    @JsonIgnore
    private Integer djSongsPerGenre = 0;
    @JsonIgnore
    private Integer djCrossfadeOverride = -1;
    @JsonIgnore
    private String djStrictness = "MEDIUM";
    @JsonIgnore
    private Integer djBpmMin = 0;
    @JsonIgnore
    private Integer djBpmMax = 0;
    @JsonIgnore
    private Integer djMaxConsecutiveByArtist = 0; // 0 = unlimited, else max songs per artist in a row
    @JsonIgnore
    private Integer djSkipsBeforeGenreChange = 1; // 0 = disabled (never switch genre on skip), N>=1 = switch genre on Nth consecutive skip
    @JsonIgnore
    private Integer djYearMin = 0; // 0 = no lower bound; songs without year data are excluded when a bound is set
    @JsonIgnore
    private Integer djYearMax = 0; // 0 = no upper bound

    // Runtime-only counter of consecutive skips for the genre-change threshold (not persisted, not synced)
    @JsonIgnore
    @Transient
    private int djGenreSkipCount = 0;

    /**
     * Bumped only when a client explicitly moves the playhead (seek or a
     * completed DJ transition). Clients follow this instead of every timer
     * tick, so a background clock update never yanks another device's audio.
     */
    @Transient
    private long positionVersion = 0;

    /**
     * Identifies the application boot that produced this state. It is not
     * persisted, so a restart naturally produces a new value; clients compare it
     * to tell "the server restarted and reloaded persisted state" apart from a
     * real pause. Serialised to clients like positionVersion.
     */
    @Transient
    private String serverBootId;

    // DJ Mode transition planning (beat-aligned cross-song transitions)
    private Long djNextSongId;           // The next song to transition into
    private Double djEntryTime;          // Where in the next song to start (seconds)
    private Double djExitTime;           // Where in the current song to start crossfade
    private Boolean djTransitionPlanned; // Whether a transition has been calculated
    private Double djTransitionConfidence; // 0.0-1.0 confidence of the match
    private Integer djTransitionCrossfade; // fade length the planner actually chose (seconds)
    private Double djTransitionRate;      // playback rate for the incoming deck (1.0 = none)
    private String djTransitionReason;   // Human-readable explanation of the match

    @JsonProperty("cueSize")
    public int getCueSize() { return cue == null ? 0 : cue.size(); }

    @JsonProperty("originalCueSize")
    public int getOriginalCueSize() { return originalCue == null ? 0 : originalCue.size(); }

    @JsonProperty("lastSongsSize")
    public int getLastSongsSize() { return lastSongs == null ? 0 : lastSongs.size(); }

    public enum ShuffleMode {
        OFF,
        SHUFFLE,
        SMART_SHUFFLE
    } 
    
    public enum RepeatMode {
        OFF, // no repeat
        ONE, // repeat current song
        ALL  // repeat playlist
    }
 
}
