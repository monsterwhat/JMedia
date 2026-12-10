package API.Rest;

import API.ApiResponse;
import Controllers.VideoController;
import Models.Settings.Profile;
import Models.Settings.Session;
import Models.Settings.User;
import Models.Video.ProfileSessionState;
import Models.Video.Video;
import Models.Video.VideoState;
import Services.PlayerFailureService;
import Services.ProfileService;
import Services.ProfileSessionStateService;
import Services.SessionService;
import Services.UserService;
import Services.VideoStateService;
import Utils.IpResolutionUtils;
import io.smallrye.common.annotation.Blocking;
import io.vertx.core.http.HttpServerRequest;
import jakarta.inject.Inject;
import jakarta.ws.rs.Consumes;
import jakarta.ws.rs.GET;
import jakarta.ws.rs.POST;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.PathParam;
import jakarta.ws.rs.QueryParam;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.container.ContainerRequestContext;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

@Path("/api/video/playback")
@Produces(MediaType.APPLICATION_JSON)
public class VideoPlaybackAPI {

    private static final Logger LOG = LoggerFactory.getLogger(VideoPlaybackAPI.class);

    @Inject
    private VideoController videoController;

    @Inject
    private PlayerFailureService playerFailureService;

    @Inject
    private HttpServerRequest vertxRequest;

    @Inject
    private VideoStateService videoStateService;

    @Inject
    private ProfileSessionStateService profileSessionStateService;
    
    @Inject
    Services.VideoService videoService;
    
    @Inject
    Services.VideoMetadataService videoMetadataService;

    @Inject
    Services.ProfileService profileService;

    @Inject
    SessionService sessionService;

    @Inject
    UserService userService;
    
    @Inject
    ExecutorService executor;
    
    @Inject
    API.WS.VideoSocket videoSocket;

    @Inject
    Services.AudioPreferenceEngine audioPreferenceEngine;

    private User currentUser(HttpHeaders headers) {
        String sessionId = getSessionId(headers);
        if (sessionId == null) return null;
        Session session = sessionService.findBySessionId(sessionId);
        if (session == null || !session.active) return null;
        try {
            return userService.findById(Long.parseLong(session.userId));
        } catch (NumberFormatException e) {
            return null;
        }
    }

    private String getSessionId(HttpHeaders headers) {
        if (headers.getCookies() != null && headers.getCookies().containsKey("JMEDIA_SESSION")) {
            return headers.getCookies().get("JMEDIA_SESSION").getValue();
        }
        return null;
    }

    private Response requireProfileAccess(Long profileId, User user) {
        if (profileId == null) return null;
        if (user == null) {
            return Response.status(Response.Status.UNAUTHORIZED).entity("{\"error\":\"Authentication required\"}").build();
        }
        Profile profile = profileService.findById(profileId);
        if (profile == null || profile.userId == null || !profile.userId.equals(user.id)) {
            return Response.status(Response.Status.FORBIDDEN).entity("{\"error\":\"Profile access denied\"}").build();
        }
        return null;
    }

    @POST
    @Path("/toggle")
    @Blocking
    public Response togglePlay(@QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            // togglePlay() sends the player an absolute "set-playing" command (players no
            // longer take play/pause from state broadcasts), so no "toggle-play" here.
            videoController.togglePlay(profileId);
            return Response.ok("{\"success\":true,\"message\":\"Playback toggled\"}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/play/{videoId}")
    @Blocking
    public Response playVideo(@PathParam("videoId") Long videoId, @QueryParam("startTime") Double startTime, @QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            videoController.selectVideo(videoId, startTime, profileId);
            
            // Check if we need to enrich with IntroDB data on-demand
            executor.submit(() -> {
                io.quarkus.arc.ManagedContext requestContext = io.quarkus.arc.Arc.container().requestContext();
                if (!requestContext.isActive()) {
                    requestContext.activate();
                }
                try {
                    Models.Video.Video video = videoService.findById(videoId);
                    if (video != null && "episode".equalsIgnoreCase(video.type)) {
                        // If intro data is missing, try to fetch it now
                        if (video.introStart == null) {
                            System.out.println("Triggering on-demand IntroDB fetch for video: " + video.title);
                            videoMetadataService.enrichVideoWithIntroData(video);
                        }
                    }
                } catch (Exception e) {
                    System.err.println("Error in on-demand IntroDB fetch: " + e.getMessage());
                } finally {
                    if (requestContext.isActive()) {
                        requestContext.deactivate();
                    }
                }
            });
            
            return Response.ok("{\"success\":true,\"message\":\"Video playing\"}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/play")
    @Blocking
    public Response play(@QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            var currentState = profileId != null ? videoController.getState(profileId) : profileSessionStateService.getOrCreate();
            if (currentState != null && currentState.currentVideoId != null) {
                videoController.togglePlay(profileId);
                return Response.ok("{\"success\":true,\"message\":\"Resumed playback\"}").build();
            } else {
                return Response.status(Response.Status.BAD_REQUEST)
                               .entity("{\"success\":false,\"error\":\"No video selected\"}").build();
            }
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/pause")
    @Blocking
    public Response pauseVideo(@QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            var state = videoController.getState(profileId);
            if (state != null && state.playing) {
                videoController.togglePlay(profileId);
            }
            return Response.ok("{\"success\":true,\"message\":\"Video paused\"}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/next")
    @Blocking
    public Response nextVideo(@QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            videoController.next(profileId);
            videoSocket.broadcastCommand("next", new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode(), profileId);
            return Response.ok("{\"success\":true,\"message\":\"Next video\"}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/previous")
    @Blocking
    public Response previousVideo(@QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            videoController.previous(profileId);
            videoSocket.broadcastCommand("previous", new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode(), profileId);
            return Response.ok("{\"success\":true,\"message\":\"Previous video\"}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/seek/{seconds}")
    @Blocking
    public Response seekTo(@PathParam("seconds") double seconds, @QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            // setSeconds sends the player its "seek" command (REST and WS seeks alike).
            videoController.setSeconds(seconds, profileId);
            return Response.ok("{\"success\":true,\"message\":\"Seeked to " + seconds + " seconds\",\"position\":" + seconds + "}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/volume/{level}")
    @Blocking
    public Response setVolume(@PathParam("level") float level, @QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            // Validate volume level (0.0 to 1.0)
            if (level < 0.0f || level > 1.0f) {
                return Response.status(Response.Status.BAD_REQUEST)
                           .entity("{\"success\":false,\"error\":\"Volume level must be between 0.0 and 1.0\"}").build();
            }
            
            videoController.changeVolume(level, profileId);
            return Response.ok("{\"success\":true,\"message\":\"Volume set to " + (level * 100) + "%\",\"volume\":" + level + "}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/volume")
    @Blocking
    public Response setVolumeFromQuery(@QueryParam("level") Float level, @QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Response denied = requireProfileAccess(profileId, currentUser(headers));
        if (denied != null) return denied;
        if (level == null) {
            return Response.status(Response.Status.BAD_REQUEST)
                       .entity("{\"success\":false,\"error\":\"Volume level parameter required\"}").build();
        }
        return setVolume(level.floatValue(), profileId, headers);
    }

    @POST
    @Path("/progress")
    @Blocking
    public Response reportProgress(@QueryParam("videoId") Long videoId, @QueryParam("time") double seconds, @QueryParam("playing") boolean playing, @QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            if (videoId != null) {
                Video video = Video.findById(videoId);
                if (video != null) {
                    // Update per-profile progress (no global Video writes)
                    videoStateService.updateProgress(video, seconds, profileId);

                    // Update current session state if this video is active
                    ProfileSessionState currentState = profileId != null ? videoController.getState(profileId) : videoController.getState();
                    if (videoId.equals(currentState.currentVideoId)) {
                        // Skip session-state sync when a PLAY report is stale relative to a
                        // recent command — only the DB progress is updated in that case.
                        // A PAUSE report is never skipped: landing it broadcasts playing=false
                        // so the phantom clock stops force-playing the video.
                        if (!playing || !videoController.isReportStale(currentState, seconds)) {
                            currentState.currentTime = seconds;
                            currentState.playing = playing;
                            videoController.updateState(currentState, true);
                        }
                    }
                }
            }

            return Response.ok("{\"success\":true}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    /**
     * Client-side player failure dump. The player cannot report a decoder that
     * shows a black picture while the server believes the stream is healthy, so
     * it sends the media state, recovery history, browser capabilities and
     * recent resource timings. Stored by {@link PlayerFailureService} for the
     * admin Activity board.
     */
    @POST
    @Path("/failure")
    @Consumes(MediaType.APPLICATION_JSON)
    @Blocking
    public Response reportPlayerFailure(Map<String, Object> body,
                                        @QueryParam("profileId") Long profileId,
                                        @Context HttpHeaders headers,
                                        @Context ContainerRequestContext requestContext) {
        User user = currentUser(headers);
        if (user == null) {
            return Response.status(Response.Status.UNAUTHORIZED)
                    .entity(ApiResponse.error("Authentication required")).build();
        }
        if (profileId == null && body != null && body.get("profileId") != null) {
            try {
                profileId = Long.parseLong(String.valueOf(body.get("profileId")));
            } catch (NumberFormatException e) {
                LOG.debug("Player failure report carried a non-numeric profileId: {}", body.get("profileId"));
            }
        }
        Response denied = requireProfileAccess(profileId, user);
        if (denied != null) return denied;
        if (body == null || body.isEmpty()) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error("Failure report body required")).build();
        }
        String clientIp = null;
        try {
            clientIp = IpResolutionUtils.getClientIp(requestContext, vertxRequest);
        } catch (RuntimeException e) {
            LOG.warn("Player failure: could not resolve the client IP for user {}: {}", user.id, e.getMessage());
        }
        try {
            Map<String, Object> stored = playerFailureService.record(
                    user, profileId, body, clientIp, headers.getHeaderString("User-Agent"));
            return Response.ok(ApiResponse.success(Map.of(
                    "id", stored.get("id"),
                    "receivedAt", stored.get("receivedAt")))).build();
        } catch (RuntimeException e) {
            LOG.error("Player failure report could not be stored for user={} profile={} video={}: {}",
                    user.id, profileId, body.get("videoId"), e.getMessage(), e);
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                    .entity(ApiResponse.error("Could not store the failure report")).build();
        }
    }

    @GET
    @Path("/current")
    @Blocking
    public Response getCurrentVideo(@QueryParam("profileId") Long profileId, @Context HttpHeaders headers) {
        try {
            Response denied = requireProfileAccess(profileId, currentUser(headers));
            if (denied != null) return denied;
            // The sidebar/remote controller pins its own profile via query param; the
            // fallback keeps the user-context resolve for callers that omit it.
            var currentState = profileId != null ? videoController.getState(profileId) : videoController.getState();
            if (currentState == null) {
                return Response.ok("{\"success\":true,\"video\":null,\"message\":\"No current video\"}").build();
            }
            
            Long currentVideoId = currentState.currentVideoId;
            if (currentVideoId == null) {
                return Response.ok("{\"success\":true,\"video\":null,\"message\":\"No current video\"}").build();
            }
            
            Video video = Video.findById(currentVideoId);
            String title = video != null ? video.title : "Unknown";
            String seriesTitle = video != null ? video.seriesTitle : null;
            String episodeTitle = video != null && "episode".equals(video.type) ? video.episodeTitle : title;
            double duration = video != null && video.duration != null ? video.duration / 1000.0 : 0;
            
            StringBuilder response = new StringBuilder();
            response.append("{\"success\":true,")
                   .append("\"video\":{")
                   .append("\"id\":").append(currentVideoId).append(",")
                   .append("\"title\":\"").append(safeString(title)).append("\",")
                   .append("\"seriesTitle\":\"").append(safeString(seriesTitle)).append("\",")
                   .append("\"episodeTitle\":\"").append(safeString(episodeTitle)).append("\",")
                   .append("\"seasonNumber\":").append(video != null && video.seasonNumber != null ? video.seasonNumber : "null").append(",")
                   .append("\"currentTime\":").append(currentState.currentTime).append(",")
                   .append("\"duration\":").append(duration).append(",")
                   .append("\"playing\":").append(currentState.playing).append(",")
                   .append("\"volume\":").append(currentState.volume)
                   .append("},")
                   .append("\"message\":\"Current video state retrieved\"")
                   .append("}");
            
            return Response.ok(response.toString()).build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }
    
    private String safeString(String str) {
        if (str == null) return "";
        StringBuilder sb = new StringBuilder(str.length());
        for (int i = 0; i < str.length(); i++) {
            char c = str.charAt(i);
            switch (c) {
                case '\\': sb.append("\\\\"); break;
                case '"':  sb.append("\\\""); break;
                case '\n': sb.append("\\n"); break;
                case '\r': sb.append("\\r"); break;
                case '\t': sb.append("\\t"); break;
                default:
                    if (c < 0x20) {
                        sb.append(String.format("\\u%04x", (int) c));
                    } else {
                        sb.append(c);
                    }
            }
        }
        return sb.toString();
    }

    @POST
    @Path("/audio-preference")
    @Blocking
    public Response updateAudioPreference(@QueryParam("videoId") Long videoId, 
                                          @QueryParam("trackId") Long trackId,
                                          @QueryParam("language") String language) {
        try {
            if (videoId == null) {
                return Response.status(Response.Status.BAD_REQUEST)
                           .entity("{\"success\":false,\"error\":\"videoId required\"}").build();
            }
            
            videoService.updateAudioTrackPreference(videoId, trackId, language);
            return Response.ok("{\"success\":true,\"message\":\"Audio preference updated\"}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @GET
    @Path("/next/{videoId}")
    @Blocking
    public Response getNextEpisode(@PathParam("videoId") Long videoId) {
        try {
            Models.Video.Video current = Models.Video.Video.findById(videoId);
            if (current == null || current.seriesTitle == null || current.episodeNumber == null) {
                return Response.ok("{\"nextVideoId\":null}").build();
            }

            // Find next episode in the same series
            Models.Video.Video next = Models.Video.Video.find(
                "seriesTitle = ?1 and seasonNumber = ?2 and episodeNumber > ?3 and type = 'episode' and (folder is null or folder = '') order by episodeNumber asc",
                current.seriesTitle, current.seasonNumber, current.episodeNumber
            ).firstResult();

            if (next == null && current.seasonNumber != null) {
                // Try next season
                next = Models.Video.Video.find(
                    "seriesTitle = ?1 and seasonNumber > ?2 and type = 'episode' and (folder is null or folder = '') order by seasonNumber asc, episodeNumber asc",
                    current.seriesTitle, current.seasonNumber
                ).firstResult();
            }

            return Response.ok("{\"nextVideoId\":" + (next != null ? next.id : "null") + "}").build();
        } catch (Exception e) {
            return Response.ok("{\"nextVideoId\":null}").build();
        }
    }

    @GET
    @Path("/previous/{videoId}")
    @Blocking
    public Response getPreviousEpisode(@PathParam("videoId") Long videoId) {
        try {
            Models.Video.Video current = Models.Video.Video.findById(videoId);
            if (current == null || current.seriesTitle == null || current.episodeNumber == null) {
                return Response.ok("{\"previousVideoId\":null}").build();
            }

            // Find previous episode in the same series
            Models.Video.Video prev = Models.Video.Video.find(
                "seriesTitle = ?1 and seasonNumber = ?2 and episodeNumber < ?3 and type = 'episode' and (folder is null or folder = '') order by episodeNumber desc",
                current.seriesTitle, current.seasonNumber, current.episodeNumber
            ).firstResult();

            if (prev == null && current.seasonNumber != null && current.seasonNumber > 1) {
                // Try previous season - get last episode
                prev = Models.Video.Video.find(
                    "seriesTitle = ?1 and seasonNumber < ?2 and type = 'episode' and (folder is null or folder = '') order by seasonNumber desc, episodeNumber desc",
                    current.seriesTitle, current.seasonNumber
                ).firstResult();
            }

            return Response.ok("{\"previousVideoId\":" + (prev != null ? prev.id : "null") + "}").build();
        } catch (Exception e) {
            return Response.ok("{\"previousVideoId\":null}").build();
        }
    }

    // ==================== SUBTITLE/AUDIO TRACK SELECTION ====================

    @POST
    @Path("/select-subtitle")
    @Blocking
    public Response selectSubtitle(@QueryParam("videoId") Long videoId,
                                   String body) {
        try {
            if (videoId == null) {
                return Response.status(Response.Status.BAD_REQUEST)
                       .entity("{\"success\":false,\"error\":\"videoId required\"}").build();
            }
            
            Video video = Video.findById(videoId);
            if (video == null) {
                return Response.status(Response.Status.NOT_FOUND)
                       .entity("{\"success\":false,\"error\":\"Video not found\"}").build();
            }
            
            com.fasterxml.jackson.databind.ObjectMapper objMapper = new com.fasterxml.jackson.databind.ObjectMapper();
            com.fasterxml.jackson.databind.JsonNode bodyNode = objMapper.readTree(body);
            int index = bodyNode.has("index") ? bodyNode.get("index").asInt(-1) : -1;
            
            com.fasterxml.jackson.databind.node.ObjectNode payload = objMapper.createObjectNode();
            payload.put("index", index);
            // Forward the track id when the caller has one: the sidebar's list is
            // not in the player menu's (preference-sorted) order, so the index
            // alone can identify a different track on the receiving side.
            if (bodyNode.hasNonNull("id")) {
                payload.put("id", bodyNode.get("id").asText());
            }
            videoSocket.broadcastCommand("select-subtitle", payload);
            
            return Response.ok("{\"success\":true}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @POST
    @Path("/select-audio")
    @Blocking
    public Response selectAudio(@QueryParam("videoId") Long videoId,
                                String body) {
        try {
            if (videoId == null) {
                return Response.status(Response.Status.BAD_REQUEST)
                       .entity("{\"success\":false,\"error\":\"videoId required\"}").build();
            }
            
            Video video = Video.findById(videoId);
            if (video == null) {
                return Response.status(Response.Status.NOT_FOUND)
                       .entity("{\"success\":false,\"error\":\"Video not found\"}").build();
            }
            
            com.fasterxml.jackson.databind.ObjectMapper objMapper = new com.fasterxml.jackson.databind.ObjectMapper();
            com.fasterxml.jackson.databind.JsonNode bodyNode = objMapper.readTree(body);
            int index = bodyNode.has("index") ? bodyNode.get("index").asInt(0) : 0;
            
            com.fasterxml.jackson.databind.node.ObjectNode payload = objMapper.createObjectNode();
            payload.put("index", index);
            videoSocket.broadcastCommand("select-audio", payload);
            
            return Response.ok("{\"success\":true}").build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @GET
    @Path("/subtitle-tracks")
    @Blocking
    public Response getSubtitleTracks(@QueryParam("videoId") Long videoId) {
        try {
            if (videoId == null) {
                return Response.ok("{\"tracks\":[],\"activeTrackId\":null}").build();
            }
            
            Video video = Video.findById(videoId);
            if (video == null || video.subtitleTracks == null || video.subtitleTracks.isEmpty()) {
                return Response.ok("{\"tracks\":[],\"activeTrackId\":null}").build();
            }
            
            StringBuilder sb = new StringBuilder();
            sb.append("{\"tracks\":[");
            boolean first = true;
            Long activeTrackId = null;
            for (Models.Video.SubtitleTrack track : video.subtitleTracks) {
                if (!track.isActive) continue;
                if (!first) sb.append(",");
                first = false;
                sb.append("{")
                  .append("\"id\":").append(track.id).append(",")
                  .append("\"languageCode\":\"").append(safeString(track.languageCode)).append("\",")
                  .append("\"languageName\":\"").append(safeString(track.languageName)).append("\",")
                  .append("\"displayName\":\"").append(safeString(track.displayName)).append("\",")
                  .append("\"isForced\":").append(track.isForced).append(",")
                  .append("\"isSDH\":").append(track.isSDH).append(",")
                  .append("\"isDefault\":").append(track.isDefault).append(",")
                  .append("\"trackIndex\":").append(track.trackIndex != null ? track.trackIndex : "null")
                  .append("}");
                if (track.isDefault && activeTrackId == null) {
                    activeTrackId = track.id;
                }
            }
            sb.append("],\"activeTrackId\":").append(activeTrackId != null ? activeTrackId : "null").append("}");
            
            return Response.ok(sb.toString()).build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }

    @GET
    @Path("/audio-tracks")
    @Blocking
    public Response getAudioTracks(@QueryParam("videoId") Long videoId) {
        try {
            if (videoId == null) {
                return Response.ok("{\"tracks\":[],\"activeTrackId\":null}").build();
            }
            
            Video video = Video.findById(videoId);
            if (video == null || video.audioTracks == null || video.audioTracks.isEmpty()) {
                return Response.ok("{\"tracks\":[],\"activeTrackId\":null}").build();
            }
            
            if (video.defaultAudioTrackId != null) {
                boolean exists = video.audioTracks.stream().anyMatch(t -> t.isActive && video.defaultAudioTrackId.equals(t.id));
                if (exists) {
                    // Saved per-video preference keeps absolute priority
                }
            }
            StringBuilder sb = new StringBuilder();
            sb.append("{\"tracks\":[");
            boolean first = true;
            for (Models.Video.AudioTrack track : video.audioTracks) {
                if (!track.isActive) continue;
                if (!first) sb.append(",");
                first = false;
                sb.append("{")
                  .append("\"id\":").append(track.id).append(",")
                  .append("\"languageCode\":\"").append(safeString(track.languageCode)).append("\",")
                  .append("\"languageName\":\"").append(safeString(track.languageName)).append("\",")
                  .append("\"displayName\":\"").append(safeString(track.displayName)).append("\",")
                  .append("\"isDefault\":").append(track.isDefault).append(",")
                  .append("\"trackIndex\":").append(track.trackIndex != null ? track.trackIndex : "null")
                  .append("}");
            }
            Long activeTrackId = video.defaultAudioTrackId;
            final Long initialActiveId = activeTrackId;
            if (activeTrackId == null || video.audioTracks.stream().noneMatch(t -> t.isActive && initialActiveId.equals(t.id))) {
                try {
                    String prefLang = video.preferredAudioLanguage != null && !video.preferredAudioLanguage.isBlank()
                            ? video.preferredAudioLanguage : "eng";
                    java.util.List<Models.Video.AudioTrack> active = video.audioTracks.stream().filter(t -> t.isActive).collect(java.util.stream.Collectors.toList());
                    Models.Video.AudioTrack best = audioPreferenceEngine.selectBestAudioTrack(active, prefLang);
                    if (best != null) activeTrackId = best.id;
                } catch (Exception ex) {
                    org.slf4j.LoggerFactory.getLogger(VideoPlaybackAPI.class).warn("Failed to compute active audio track for video {}: {}", videoId, ex.getMessage(), ex);
                }
            }
            final Long finalActiveId = activeTrackId;
            if (finalActiveId != null && video.audioTracks.stream().noneMatch(t -> t.isActive && finalActiveId.equals(t.id))) {
                activeTrackId = null;
            }
            sb.append("],\"activeTrackId\":").append(activeTrackId != null ? activeTrackId : "null").append("}");
            
            return Response.ok(sb.toString()).build();
        } catch (Exception e) {
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR)
                       .entity("{\"success\":false,\"error\":\"Internal server error\"}").build();
        }
    }
}
