package Services;

import Models.Settings.XtreamSession;
import io.quarkus.scheduler.Scheduled;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.transaction.Transactional;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.time.Instant;
import java.time.temporal.ChronoUnit;
import java.util.List;
import java.util.UUID;

@ApplicationScoped
public class XtreamSessionService {

    private static final Logger LOG = LoggerFactory.getLogger(XtreamSessionService.class);
    private static final long STALE_LIVE_SECONDS = 180;
    private static final long SAFETY_STALE_SECONDS = 600;
    private static final long PRUNE_AGE_DAYS = 30;
    /** Heartbeat writes are throttled to this granularity (range-request players). */
    private static final long HEARTBEAT_MIN_INTERVAL_SECONDS = 15;

    @Transactional
    public XtreamSession startSession(String type, String username, String userId, Long streamId,
                                      String ext, String ipAddress) {
        return startSession(type, username, userId, streamId, ext, ipAddress, null, null);
    }

    @Transactional
    public XtreamSession startSession(String type, String username, String userId, Long streamId,
                                      String ext, String ipAddress, String userAgent, String title) {
        XtreamSession session = new XtreamSession();
        session.sessionId = UUID.randomUUID().toString();
        session.userId = userId;
        session.username = username;
        session.type = type;
        session.streamId = streamId;
        session.ext = ext;
        session.ipAddress = ipAddress;
        session.userAgent = userAgent;
        session.title = title;
        session.startedAt = Instant.now();
        session.lastActivity = Instant.now();
        session.active = true;
        session.durationSeconds = 0;
        session.persist();
        LOG.info("Xtream session started: sessionId={} type={} streamId={} user={} ip={} title={}",
                session.sessionId, type, streamId, username, ipAddress, title);
        return session;
    }

    /**
     * One row per playback instead of one per HTTP Range request.
     *
     * <p>A progressive VOD playback is many requests: IPTV clients fetch the file
     * in byte ranges, so the old start-a-row-per-request behaviour ended every row
     * as soon as its range completed and made the activity board flicker (or lose
     * the row between ranges). Reuse the active row for the same user, type and
     * stream while it is still within its liveness window, and refresh it; only a
     * new playback (after the reaper, a reached end or an error) starts a row.
     */
    @Transactional
    public XtreamSession startOrReuse(String type, String username, String userId, Long streamId,
                                      String ext, String ipAddress, String userAgent, String title) {
        Instant now = Instant.now();
        long window = "live".equals(type) ? STALE_LIVE_SECONDS : SAFETY_STALE_SECONDS;
        XtreamSession existing = XtreamSession
                .find("username = ?1 and type = ?2 and streamId = ?3 and active = true order by startedAt desc",
                        username, type, streamId)
                .firstResult();
        if (existing != null && existing.lastActivity != null
                && existing.lastActivity.plusSeconds(window).isAfter(now)) {
            boolean changed = false;
            if (existing.lastActivity == null
                    || ChronoUnit.SECONDS.between(existing.lastActivity, now) >= HEARTBEAT_MIN_INTERVAL_SECONDS) {
                existing.lastActivity = now;
                changed = true;
            }
            if (userAgent != null && !userAgent.isBlank() && !userAgent.equals(existing.userAgent)) {
                existing.userAgent = userAgent;
                changed = true;
            }
            if (title != null && !title.isBlank() && !title.equals(existing.title)) {
                existing.title = title;
                changed = true;
            }
            if (changed) {
                existing.persist();
            }
            LOG.debug("Reusing Xtream session {} for {} {} (stream {})", existing.sessionId, username, type, streamId);
            return existing;
        }
        return startSession(type, username, userId, streamId, ext, ipAddress, userAgent, title);
    }

    /**
     * Refreshes the heartbeat of a reused session. Throttled: a range-request
     * player can call this many times per second, and liveness only needs to be
     * accurate to a few seconds.
     */
    @Transactional
    public void bumpActivity(XtreamSession session, Instant at) {
        if (session == null || session.id == null) {
            return;
        }
        touch(XtreamSession.findById(session.id), at);
    }

    /**
     * Heartbeat a session by its id, used by HLS playback where the only handle
     * on the Xtream row is the id stored on the HLS session.
     */
    @Transactional
    public void bumpBySessionId(String sessionId, Instant at) {
        if (sessionId == null || sessionId.isBlank()) {
            return;
        }
        touch(XtreamSession.findBySessionId(sessionId), at);
    }

    private void touch(XtreamSession managed, Instant at) {
        if (managed == null || !managed.active) {
            return;
        }
        Instant now = at != null ? at : Instant.now();
        if (managed.lastActivity != null
                && ChronoUnit.SECONDS.between(managed.lastActivity, now) < HEARTBEAT_MIN_INTERVAL_SECONDS) {
            return;
        }
        managed.lastActivity = now;
        managed.persist();
    }

    @Transactional
    public void endSession(XtreamSession session, String reason) {
        endSession(session, reason, false);
    }

    @Transactional
    public void endSession(XtreamSession session, String reason, boolean reachedEnd) {
        if (session == null || session.id == null) {
            return;
        }
        // Re-fetch inside this transaction: the passed instance is detached
        // (startSession's transaction already committed before streaming ends),
        // and persist() on a detached entity throws EntityExistsException.
        // Dirty checking on the managed copy flushes the update on commit.
        XtreamSession managed = XtreamSession.findById(session.id);
        if (managed == null) {
            LOG.debug("Xtream session id={} not found, ignoring end with reason {}", session.id, reason);
            return;
        }
        if (managed.endedAt != null) {
            LOG.debug("Xtream session {} already ended, ignoring end with reason {}", managed.sessionId, reason);
            return;
        }
        Instant now = Instant.now();
        managed.endedAt = now;
        managed.durationSeconds = ChronoUnit.SECONDS.between(managed.startedAt, now);
        managed.endReason = reason;
        managed.active = false;
        managed.lastActivity = now;
        if (reachedEnd) {
            managed.reachedEnd = Boolean.TRUE;
        }
        LOG.info("Xtream session ended: sessionId={} duration={}s reason={} reachedEnd={}",
                managed.sessionId, managed.durationSeconds, reason, reachedEnd);
    }

    @Transactional
    public void endByDeviceToken(String deviceToken, String reason) {
        if (deviceToken == null || !deviceToken.startsWith("xtream:")) {
            return;
        }
        String sessionId = deviceToken.substring(7);
        XtreamSession session = XtreamSession.findBySessionId(sessionId);
        if (session == null) {
            LOG.debug("No Xtream session record for deviceToken {}", deviceToken);
            return;
        }
        endSession(session, reason);
    }

    /**
     * Startup reconciliation: a restart destroys every HLS session and its
     * encoder, so rows left active belong to dead streams. Close them now
     * instead of waiting for the stale reaper and showing them as live.
     */
    @Transactional
    public int closeActiveOnStartup() {
        List<XtreamSession> active = XtreamSession.find("active = true").list();
        for (XtreamSession session : active) {
            endSession(session, "server-restart");
        }
        if (!active.isEmpty()) {
            LOG.info("Closed {} Xtream sessions left active by a server restart", active.size());
        }
        return active.size();
    }

    /**
     * Refresh the heartbeat of the caller's most recent active live session.
     *
     * <p>The positional parameter used to be declared but never bound, so
     * Hibernate threw {@code QueryParameterException: No argument for ordinal
     * parameter '?1'} before the query ever ran. Because this is called for
     * every live HLS segment, live playback died right after the playlist
     * loaded: the manifest answered 200 and every segment answered 500. It also
     * meant live sessions were never kept alive, so the 180s stale reaper closed
     * each one and recorded it as "disconnected".
     *
     * @return true when a live session row was found and touched
     */
    @Transactional
    public boolean bumpLiveActivity(String username) {
        if (username == null || username.isBlank()) {
            return false;
        }
        XtreamSession session = XtreamSession
                .find("username = ?1 and type = 'live' and active = true order by startedAt desc",
                        username)
                .firstResult();
        if (session == null) {
            return false;
        }
        session.lastActivity = Instant.now();
        session.persist();
        return true;
    }

    @Transactional
    public XtreamSession findBySessionId(String sessionId) {
        if (sessionId == null || sessionId.isBlank()) {
            return null;
        }
        return XtreamSession.findBySessionId(sessionId);
    }

    @Transactional
    public List<XtreamSession> listRecent(int limit) {
        return XtreamSession.find("order by startedAt desc").page(0, limit).list();
    }

    @Transactional
    public long clearHistory() {
        long count = XtreamSession.deleteAll();
        LOG.info("Cleared Xtream session history: {} records", count);
        return count;
    }

    @Scheduled(every = "60s")
    @Transactional
    public void closeStaleSessions() {
        List<XtreamSession> active = XtreamSession.find("active = true").list();
        Instant now = Instant.now();
        int closed = 0;
        for (XtreamSession s : active) {
            if (s.lastActivity == null) {
                continue;
            }
            if ("live".equals(s.type)) {
                if (s.lastActivity.plusSeconds(STALE_LIVE_SECONDS).isBefore(now)) {
                    endSession(s, "disconnected");
                    closed++;
                }
            } else {
                if (s.lastActivity.plusSeconds(SAFETY_STALE_SECONDS).isBefore(now)) {
                    endSession(s, "timeout");
                    closed++;
                }
            }
        }
        if (closed > 0) {
            LOG.info("Closed {} stale Xtream sessions", closed);
        }
    }

    @Scheduled(every = "12h")
    @Transactional
    public void pruneExpiredSessions() {
        Instant cutoff = Instant.now().minus(PRUNE_AGE_DAYS, ChronoUnit.DAYS);
        long ended = XtreamSession.delete("endedAt != null and endedAt < ?1", cutoff);
        long zombies = XtreamSession.delete("endedAt is null and startedAt < ?1", cutoff);
        if (ended > 0 || zombies > 0) {
            LOG.info("Pruned Xtream sessions: {} ended, {} zombie active", ended, zombies);
        }
    }
}