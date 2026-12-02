package API.Rest;

import Models.Settings.Profile;
import Models.Settings.User;
import Services.AuthService;
import Services.HlsService;
import Services.ProfileService;
import Services.SettingsService;
import jakarta.inject.Inject;
import jakarta.ws.rs.*;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;
import java.nio.file.Files;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

@Path("/api/hls")
public class HlsResource {

    private static final Logger LOG = LoggerFactory.getLogger(HlsResource.class);

    @Inject HlsService hlsService;
    @Inject AuthService authService;
    @Inject ProfileService profileService;
    @Inject SettingsService settingsService;
    @Inject Services.XtreamSessionService xtreamSessionService;

    @Context HttpHeaders headers;

    @POST
    @Path("/session/{videoId}")
    @Produces(MediaType.APPLICATION_JSON)
    public HlsService.SessionInfo createSession(@PathParam("videoId") Long videoId,
                                                @QueryParam("start") Double startSeconds,
                                                @QueryParam("profileId") Long profileId,
                                                @QueryParam("audioTrack") Integer audioTrackIndex,
                                                @QueryParam("quality") Integer qualityHeight,
                                                @QueryParam("device") String deviceToken,
                                                @QueryParam("codecs") String codecs,
                                                @QueryParam("audioCodecs") String audioCodecs,
                                                @HeaderParam("User-Agent") String userAgent) {
        User currentUser = authService.getCurrentUser(headers);
        if (currentUser == null) {
            throw new WebApplicationException(Response.status(Response.Status.UNAUTHORIZED).build());
        }
        Long effectiveProfileId = profileId;
        if (effectiveProfileId == null) {
            Profile active = settingsService.getActiveProfile(currentUser.id);
            effectiveProfileId = active != null ? active.id : null;
        }
        Profile profile = effectiveProfileId != null ? profileService.findById(effectiveProfileId) : null;
        if (profile == null || !currentUser.id.equals(profile.userId)) {
            throw new WebApplicationException(Response.status(Response.Status.FORBIDDEN).build());
        }
        try {
            double start = startSeconds != null ? startSeconds : 0.0;
            HlsService.HlsSession session = hlsService.createSession(videoId, start, effectiveProfileId,
                    audioTrackIndex, qualityHeight, deviceToken, codecs, userAgent, audioCodecs);
            String playlistUrl = "/api/hls/master/" + session.sessionId + ".m3u8";
            return new HlsService.SessionInfo(session.sessionId, playlistUrl, session.effectiveStartSeconds);
        } catch (Exception e) {
            LOG.error("Failed to create HLS session for video {}: {}", videoId, e.getMessage(), e);
            throw new WebApplicationException("Failed to create HLS session: " + e.getMessage(), Response.Status.INTERNAL_SERVER_ERROR);
        }
    }

    @GET
    @Path("/master/{sessionId}.m3u8")
    @Produces("application/vnd.apple.mpegurl")
    public Response getMasterPlaylist(@PathParam("sessionId") String sessionId) {
        if (!canAccess(sessionId)) {
            return Response.status(Response.Status.FORBIDDEN).build();
        }
        String playlist = hlsService.getMasterPlaylist(sessionId);
        if (playlist == null) {
            return Response.status(Response.Status.NOT_FOUND).build();
        }
        return Response.ok(playlist).type("application/vnd.apple.mpegurl").build();
    }

    @GET
    @Path("/playlist/{sessionId}/{variant}.m3u8")
    @Produces("application/vnd.apple.mpegurl")
    public Response getVariantPlaylist(@PathParam("sessionId") String sessionId, @PathParam("variant") String variant) {
        if (!canAccess(sessionId)) {
            return Response.status(Response.Status.FORBIDDEN).build();
        }
        String playlist = hlsService.getMediaPlaylist(sessionId, variant);
        if (playlist == null) {
            return Response.status(Response.Status.NOT_FOUND).build();
        }
        return Response.ok(playlist).type("application/vnd.apple.mpegurl").build();
    }

    @DELETE
    @Path("/session/{sessionId}")
    public Response destroySession(@PathParam("sessionId") String sessionId) {
        if (!canAccess(sessionId)) {
            return Response.status(Response.Status.FORBIDDEN).build();
        }
        hlsService.destroySession(sessionId);
        return Response.ok().build();
    }

    /**
     * HLS reads are exempt from the cookie filters because Xtream/IPTV clients
     * have no JMedia session. Only sessions created by the server-side Xtream
     * handler may be read with the session id alone; web sessions still require
     * a valid cookie and ownership of the session's profile.
     */
    private boolean canAccess(String sessionId) {
        HlsService.HlsSession session = hlsService.getSession(sessionId);
        if (session == null) {
            return true; // the handler below returns 404
        }
        if (session.xtreamSessionId != null) {
            heartbeatXtreamSession(session.xtreamSessionId);
            return true;
        }
        if (session.profileId == null) {
            return false;
        }
        User user = authService.getCurrentUser(headers);
        if (user == null) {
            return false;
        }
        Profile profile = profileService.findById(session.profileId);
        return profile != null && user.id.equals(profile.userId);
    }

    /**
     * Keeps the Xtream row behind a VOD HLS playback alive while its playlist and
     * segments are being fetched. Session tracking is analytics: a failure here
     * is logged and must never break playback.
     */
    private void heartbeatXtreamSession(String xtreamSessionId) {
        try {
            xtreamSessionService.bumpBySessionId(xtreamSessionId, null);
        } catch (RuntimeException e) {
            LOG.warn("Xtream session heartbeat failed for {}: {}", xtreamSessionId, e.toString());
        }
    }

    @GET
    @Path("/media/{sessionId}/{variant}/{segment}")
    @Produces({"video/iso.segment", "text/vtt"})
    public Response getSegment(@PathParam("sessionId") String sessionId, @PathParam("variant") String variant, @PathParam("segment") String segment) {
        if (!canAccess(sessionId)) {
            return Response.status(Response.Status.FORBIDDEN).build();
        }
        // Sanitize segment name to prevent path traversal
        segment = java.nio.file.Path.of(segment).getFileName().toString();
        String contentType = segment.endsWith(".vtt") ? "text/vtt" : "video/iso.segment";
        // Wait for segment to be available (up to 2s — hls.js retries 503 with backoff)
        long deadline = System.currentTimeMillis() + 2000;
        java.nio.file.Path segmentPath = hlsService.getSegmentPath(sessionId, variant, segment);
        long lastLen = -1;
        long lastLenChangeAt = System.currentTimeMillis();

        while (System.currentTimeMillis() < deadline) {
            if (segmentPath != null && Files.exists(segmentPath)) {
                // WebVTT needs X-TIMESTAMP-MAP for Apple players; ensured on serve.
                if (segment.endsWith(".vtt")) {
                    java.io.File vtt = hlsService.getVttSegmentFile(sessionId, variant, segment);
                    if (vtt != null) return Response.ok(vtt).type(contentType).build();
                } else {
                    // The file exists as soon as ffmpeg opens it, before the last
                    // fragments are written. Serving at that moment hands the player
                    // a truncated segment - the classic "audio is choppy / glitches
                    // at some segment boundaries" symptom. Only serve once the size
                    // has stopped growing.
                    long len = safeSize(segmentPath);
                    long now = System.currentTimeMillis();
                    if (len > 0 && len == lastLen && now - lastLenChangeAt >= 150) {
                        return Response.ok(segmentPath.toFile()).type(contentType).build();
                    }
                    if (len != lastLen) {
                        lastLen = len;
                        lastLenChangeAt = now;
                    }
                }
            }
            try {
                Thread.sleep(100);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                break;
            }
            segmentPath = hlsService.getSegmentPath(sessionId, variant, segment);
        }
        
        LOG.debug("Segment not ready after 2s: {}/{}/{}", sessionId, variant, segment);
        return Response.status(Response.Status.SERVICE_UNAVAILABLE).build();
    }

    @GET
    @Path("/media/{sessionId}/{variant}/init.mp4")
    @Produces("video/mp4")
    public Response getInitSegment(@PathParam("sessionId") String sessionId, @PathParam("variant") String variant) {
        if (!canAccess(sessionId)) {
            return Response.status(Response.Status.FORBIDDEN).build();
        }
        long deadline = System.currentTimeMillis() + 5000;
        long lastLen = -1;
        long lastLenChangeAt = System.currentTimeMillis();
        while (System.currentTimeMillis() < deadline) {
            java.nio.file.Path initPath = hlsService.getInitSegmentPath(sessionId, variant);
            if (initPath != null && Files.exists(initPath)) {
                // Same truncation guard as media segments: the init file exists
                // before its boxes are completely written.
                long len = safeSize(initPath);
                long now = System.currentTimeMillis();
                if (len > 0 && len == lastLen && now - lastLenChangeAt >= 150) {
                    return Response.ok(initPath.toFile()).type("video/mp4").build();
                }
                if (len != lastLen) {
                    lastLen = len;
                    lastLenChangeAt = now;
                }
            }
            try {
                Thread.sleep(100);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                break;
            }
        }
        return Response.status(Response.Status.SERVICE_UNAVAILABLE).build();
    }
    /** File size, or -1 when the file cannot be stat'ed (still being written). */
    private static long safeSize(java.nio.file.Path path) {
        try {
            return java.nio.file.Files.size(path);
        } catch (java.io.IOException e) {
            LOG.debug("Could not stat HLS media file {}: {}", path, e.getMessage());
            return -1L;
        }
    }
}