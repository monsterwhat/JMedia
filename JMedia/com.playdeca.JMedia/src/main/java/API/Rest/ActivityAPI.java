package API.Rest;

import API.ApiResponse;
import Models.Settings.Session;
import Models.Settings.User;
import Models.Settings.XtreamSession;
import Services.ActivitySnapshotService;
import Services.AdminAuditService;
import Services.AuthService;
import Services.HlsService;
import Services.PlaybackHistoryFeedService;
import Services.PlayerFailureService;
import Services.SessionService;
import Services.XtreamSessionService;
import Utils.IpResolutionUtils;
import io.smallrye.common.annotation.Blocking;
import io.vertx.core.http.HttpServerRequest;
import jakarta.inject.Inject;
import jakarta.ws.rs.GET;
import jakarta.ws.rs.POST;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.PathParam;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.DefaultValue;
import jakarta.ws.rs.QueryParam;
import jakarta.ws.rs.container.ContainerRequestContext;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;
import java.util.Map;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Admin activity snapshot and controls: one read-only call with the live
 * music/video/Xtream sessions, connected logins, system metrics and transcoder
 * state, plus the stop/revoke actions the board needs. Every control is
 * admin-only and audited.
 */
@Blocking
@Path("/api/admin/activity")
@Produces(MediaType.APPLICATION_JSON)
public class ActivityAPI {

    private static final Logger LOG = LoggerFactory.getLogger(ActivityAPI.class);

    @Inject
    ActivitySnapshotService snapshotService;

    @Inject
    AuthService authService;

    @Inject
    HlsService hlsService;

    @Inject
    XtreamSessionService xtreamSessionService;

    @Inject
    SessionService sessionService;

    @Inject
    AdminAuditService auditService;

    @Inject
    PlaybackHistoryFeedService historyFeedService;

    @Inject
    PlayerFailureService playerFailureService;

    @Inject
    HttpServerRequest vertxRequest;

    @GET
    public Response get(@Context HttpHeaders headers) {
        if (!authService.isAdmin(headers)) {
            return Response.status(Response.Status.FORBIDDEN).build();
        }
        return Response.ok(ApiResponse.success(snapshotService.snapshot())).build();
    }

    /**
     * Unified recent playback history (music, video, Xtream). Loaded on demand by
     * the board rather than on every five-second live poll.
     */
    @GET
    @Path("/history")
    public Response history(@QueryParam("limit") @DefaultValue("50") int limit,
                            @Context HttpHeaders headers) {
        if (!authService.isAdmin(headers)) {
            return forbidden();
        }
        return Response.ok(ApiResponse.success(historyFeedService.latestPerUser(limit))).build();
    }

    /**
     * Recent client-side video-player failure dumps. These carry the browser's
     * media error, decode capabilities, recovery history and resource timings,
     * which the server cannot reconstruct from a healthy-looking stream log.
     */
    @GET
    @Path("/player-failures")
    public Response playerFailures(@QueryParam("limit") @DefaultValue("50") int limit,
                                   @Context HttpHeaders headers) {
        if (!authService.isAdmin(headers)) {
            return forbidden();
        }
        int safeLimit = Math.max(1, Math.min(200, limit));
        return Response.ok(ApiResponse.success(playerFailureService.recent(safeLimit))).build();
    }

    /** Stops an HLS playback: the next playlist/segment request finds no session. */
    @POST
    @Path("/hls/{sessionId}/stop")
    public Response stopHls(@PathParam("sessionId") String sessionId,
                            @Context HttpHeaders headers,
                            @Context ContainerRequestContext requestContext) {
        User admin = requireAdmin(headers);
        if (admin == null) return forbidden();
        HlsService.HlsSession session = hlsService.getSession(sessionId);
        if (session == null) {
            return Response.status(Response.Status.NOT_FOUND)
                    .entity(ApiResponse.error("HLS session not found")).build();
        }
        hlsService.destroySession(sessionId);
        auditService.record(admin.getUsername(), clientIp(requestContext), "stop-hls",
                "hls:" + sessionId + " profile=" + session.profileId);
        return Response.ok(ApiResponse.success(Map.of("message", "HLS playback stopped"))).build();
    }

    /**
     * Ends an Xtream playback and destroys any HLS session bound to it. An
     * in-flight progressive download of the raw file cannot be aborted, but the
     * row is closed and the next request starts a fresh playback.
     */
    @POST
    @Path("/xtream/{sessionId}/stop")
    public Response stopXtream(@PathParam("sessionId") String sessionId,
                               @Context HttpHeaders headers,
                               @Context ContainerRequestContext requestContext) {
        User admin = requireAdmin(headers);
        if (admin == null) return forbidden();
        XtreamSession session = xtreamSessionService.findBySessionId(sessionId);
        if (session == null) {
            return Response.status(Response.Status.NOT_FOUND)
                    .entity(ApiResponse.error("Xtream session not found")).build();
        }
        for (Map<String, Object> hls : hlsService.snapshotSessions()) {
            if (sessionId.equals(String.valueOf(hls.get("xtreamSessionId")))) {
                Object bound = hls.get("sessionId");
                if (bound != null) {
                    hlsService.destroySession(String.valueOf(bound));
                }
            }
        }
        xtreamSessionService.endSession(session, "admin-stop");
        auditService.record(admin.getUsername(), clientIp(requestContext), "stop-xtream",
                "xtream:" + sessionId + " user=" + session.username + " type=" + session.type
                        + " stream=" + session.streamId);
        return Response.ok(ApiResponse.success(Map.of("message", "Xtream playback stopped"))).build();
    }

    /** Revokes a login session (its cookie stops being accepted). */
    @POST
    @Path("/login/{sessionId}/stop")
    public Response stopLogin(@PathParam("sessionId") String sessionId,
                              @Context HttpHeaders headers,
                              @Context ContainerRequestContext requestContext) {
        User admin = requireAdmin(headers);
        if (admin == null) return forbidden();
        String current = currentSessionId(headers);
        if (sessionId != null && sessionId.equals(current)) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error("Cannot revoke your own session")).build();
        }
        Session session = sessionService.findBySessionId(sessionId);
        if (session == null) {
            return Response.status(Response.Status.NOT_FOUND)
                    .entity(ApiResponse.error("Session not found")).build();
        }
        sessionService.revokeSession(sessionId);
        auditService.record(admin.getUsername(), clientIp(requestContext), "revoke-login",
                "login:" + sessionId + " user=" + session.username);
        return Response.ok(ApiResponse.success(Map.of("message", "Session revoked"))).build();
    }

    private User requireAdmin(HttpHeaders headers) {
        return authService.isAdmin(headers) ? authService.getCurrentUser(headers) : null;
    }

    private Response forbidden() {
        return Response.status(Response.Status.FORBIDDEN)
                .entity(ApiResponse.error("Admin access required")).build();
    }

    private String currentSessionId(HttpHeaders headers) {
        if (headers.getCookies() != null && headers.getCookies().containsKey("JMEDIA_SESSION")) {
            return headers.getCookies().get("JMEDIA_SESSION").getValue();
        }
        return null;
    }

    private String clientIp(ContainerRequestContext requestContext) {
        try {
            return IpResolutionUtils.getClientIp(requestContext, vertxRequest);
        } catch (RuntimeException e) {
            LOG.warn("Activity: could not resolve admin client IP: {}", e.toString());
            return null;
        }
    }
}
