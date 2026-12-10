package Services;

import Models.Settings.Profile;
import Models.Video.ProfileSessionState;
import io.quarkus.hibernate.orm.PersistenceUnit;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.persistence.EntityManager;
import jakarta.transaction.Transactional;

@ApplicationScoped
public class ProfileSessionStateService {

    @Inject
    SettingsService settingsService;

    @Inject
    @PersistenceUnit("video")
    EntityManager em;

    @Inject
    ProfileService profileService;

    @Transactional
    public ProfileSessionState getOrCreate() {
        Profile activeProfile = settingsService.getActiveProfile();
        if (activeProfile == null) {
            return null;
        }

        ProfileSessionState state = ProfileSessionState.find("profileId", activeProfile.id).firstResult();
        if (state == null) {
            state = new ProfileSessionState();
            state.profileId = activeProfile.id;
            state.persist();
        }
        return state;
    }

    @Transactional
    public ProfileSessionState save(ProfileSessionState state) {
        if (state != null) {
            return em.merge(state);
        }
        return null;
    }

    // Resolve the session-state row for a profile WITHOUT enlisting both
    // persistence units in one transaction: the Profile existence check runs
    // in its own REQUIRES_NEW tx (default PU), the row lookup in this tx
    // (video PU). Returns the existing row, a fresh unsaved placeholder when
    // the profile exists but has no row yet, or null when the profile is gone.
    @Transactional
    public ProfileSessionState findByProfileId(Long profileId) {
        if (profileId == null) return null;
        Profile profile = profileService.findById(profileId);
        if (profile == null) return null;
        ProfileSessionState state = ProfileSessionState.find("profileId", profile.id).firstResult();
        if (state != null) return state;
        ProfileSessionState fresh = new ProfileSessionState();
        fresh.profileId = profile.id;
        return fresh;
    }

    /**
     * Startup reconciliation: no video can still be playing when the process
     * restarts, and no desktop player page is open. Clearing the persisted
     * flags prevents the UI and the activity board from showing a phantom
     * "playing" session until a client reports its real state again.
     */
    @Transactional
    public int resetRuntimeFlags() {
        return em.createQuery(
                "UPDATE ProfileSessionState s SET s.playing = false, s.desktopPlayerOpen = false "
                        + "WHERE s.playing = true OR s.desktopPlayerOpen = true")
                .executeUpdate();
    }

    /**
     * Persisted video rows only (never the unsaved placeholder) in the video
     * unit, mapped to plain values so the caller never sees a detached entity.
     */
    @Transactional
    public java.util.List<java.util.Map<String, Object>> snapshotStates() {
        java.util.List<ProfileSessionState> rows = em
                .createQuery("SELECT s FROM ProfileSessionState s", ProfileSessionState.class)
                .getResultList();
        java.util.List<java.util.Map<String, Object>> out = new java.util.ArrayList<>();
        for (ProfileSessionState s : rows) {
            if (s == null || s.id == null || s.profileId == null) continue;
            java.util.Map<String, Object> m = new java.util.LinkedHashMap<>();
            m.put("profileId", s.profileId);
            m.put("currentVideoId", s.currentVideoId);
            m.put("currentTime", s.currentTime);
            m.put("playing", s.playing);
            m.put("volume", s.volume);
            m.put("cueSize", s.cue != null ? s.cue.size() : 0);
            m.put("cueIndex", s.cueIndex);
            m.put("lastUpdateTime", s.lastUpdateTime);
            m.put("desktopPlayerOpen", s.desktopPlayerOpen);
            out.add(m);
        }
        return out;
    }
}
