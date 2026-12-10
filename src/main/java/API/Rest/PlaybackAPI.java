package API.Rest;

import API.ApiResponse;
import Models.DTOs.DjSettingsDTO;
import Models.DTOs.PlaybackNextRequest;
import Models.Music.PlaybackState;
import Models.Settings.Profile;
import Controllers.PlaybackController;
import Services.ListeningPresenceService;
import Services.SettingsService;
import io.smallrye.common.annotation.Blocking;
import jakarta.inject.Inject;
import jakarta.ws.rs.*;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;

@Blocking
@Path("/api/music/playback")
// Most endpoints take no body, and clients post them with any (or no) content
// type; a class-level JSON restriction answered 415 to those. Any method that
// needs a body still parses it with Jackson, and absent bodies stay null.
@Consumes(MediaType.WILDCARD)
@Produces(MediaType.APPLICATION_JSON)
public class PlaybackAPI {

    @Inject
    private PlaybackController playbackController;

    @Inject
    private SettingsService settingsService;

    @Inject
    private ListeningPresenceService listeningPresenceService;

    private Profile getUserProfile(HttpHeaders headers) {
        Profile profile = settingsService.getActiveProfileFromHeaders(headers);
        // Every authenticated music API call proves a client is listening: the
        // presence service uses this to avoid auto-pausing playback when the
        // WebSocket cannot connect (it polls this API over HTTP instead).
        if (profile != null) {
            listeningPresenceService.markHttpActivity(profile.id);
        }
        return profile;
    }

    @GET
    @Path("/current/{profileId}")
    public Response getCurrentSong(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        var current = playbackController.getCurrentSong(userProfile.id);
        return Response.ok(ApiResponse.success(current)).build();
    }

    @GET
    @Path("/previousSong/{profileId}")
    public Response getPreviousSong(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        var previous = playbackController.getPreviousSong(userProfile.id);
        return Response.ok(ApiResponse.success(previous)).build();
    }

    @GET
    @Path("/nextSong/{profileId}")
    public Response getNextSong(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        var next = playbackController.getNextSong(userProfile.id);
        return Response.ok(ApiResponse.success(next)).build();
    }

    @GET
    @Path("/state/{profileId}")
    public Response getState(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        try {
            PlaybackState state = playbackController.getState(userProfile.id);
            return Response.ok(ApiResponse.success(state)).build();
        } catch (IllegalArgumentException e) {
            return Response.status(Response.Status.NOT_FOUND)
                    .entity(ApiResponse.error(e.getMessage()))
                    .build();
        }
    }

    @POST
    @Path("/toggle/{profileId}")
    public Response togglePlay(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.togglePlay(userProfile.id);
        return Response.ok(ApiResponse.success("Playback toggled")).build();
    }

    @POST
    @Path("/play/{profileId}")
    public Response play(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.resumePlayback(userProfile.id);
        return Response.ok(ApiResponse.success("Playback started")).build();
    }

    @POST
    @Path("/pause/{profileId}")
    public Response pause(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.pausePlayback(userProfile.id);
        return Response.ok(ApiResponse.success("Playback paused")).build();
    }

    @POST
    @Path("/next/{profileId}")
    public Response next(@PathParam("profileId") Long profileId, @Context HttpHeaders headers, PlaybackNextRequest request) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        Long endedSongId = request != null ? request.endedSongId : null;
        playbackController.next(userProfile.id, endedSongId);
        return Response.ok(ApiResponse.success("Skipped to next song")).build();
    }

    @POST
    @Path("/previous/{profileId}")
    public Response previous(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.previous(userProfile.id);
        return Response.ok(ApiResponse.success("Skipped to previous song")).build();
    }

    @POST
    @Path("/transition-started/{profileId}")
    public Response transitionStarted(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.handleTransitionStarted(userProfile.id);
        return Response.ok(ApiResponse.success("Transition started acknowledged")).build();
    }

    @POST
    @Path("/select/{profileId}/{id}")
    public Response selectSong(@PathParam("profileId") Long profileId, @PathParam("id") Long id, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        try {
            playbackController.selectSong(id, userProfile.id);
            return Response.ok(ApiResponse.success("Song selected")).build();
        } catch (IllegalArgumentException e) {
            return Response.status(Response.Status.NOT_FOUND)
                    .entity(ApiResponse.error(e.getMessage()))
                    .build();
        }
    }

    @POST
    @Path("/shuffle/{profileId}")
    public Response toggleShuffle(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.toggleShuffle(userProfile.id);
        return Response.ok(ApiResponse.success("Shuffle toggled")).build();
    }

    @POST
    @Path("/shuffle-set/{profileId}/{mode}")
    public Response setShuffle(@PathParam("profileId") Long profileId, @PathParam("mode") String mode, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        try {
            PlaybackState.ShuffleMode shuffleMode = PlaybackState.ShuffleMode.valueOf(mode.toUpperCase());
            playbackController.setShuffle(userProfile.id, shuffleMode);
            return Response.ok(ApiResponse.success("Shuffle mode set to " + shuffleMode)).build();
        } catch (IllegalArgumentException e) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error("Invalid shuffle mode: " + mode))
                    .build();
        }
    }

    @POST
    @Path("/repeat-set/{profileId}/{mode}")
    public Response setRepeat(@PathParam("profileId") Long profileId, @PathParam("mode") String mode, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        try {
            PlaybackState.RepeatMode repeatMode = PlaybackState.RepeatMode.valueOf(mode.toUpperCase());
            playbackController.setRepeat(userProfile.id, repeatMode);
            return Response.ok(ApiResponse.success("Repeat mode set to " + repeatMode)).build();
        } catch (IllegalArgumentException e) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error("Invalid repeat mode: " + mode))
                    .build();
        }
    }

    @POST
    @Path("/dj-mode/{profileId}")
    public Response toggleDjMode(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.toggleDjMode(userProfile.id);
        return Response.ok(ApiResponse.success("DJ Mode toggled")).build();
    }

    @POST
    @Path("/dj-mode-set/{profileId}/{active}")
    public Response setDjMode(@PathParam("profileId") Long profileId, @PathParam("active") boolean active, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.setDjMode(userProfile.id, active);
        return Response.ok(ApiResponse.success("DJ Mode set to " + active)).build();
    }

    @GET
    @Path("/dj-settings/{profileId}")
    public Response getDjSettings(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        DjSettingsDTO dto = playbackController.getDjSettings(userProfile.id);
        return Response.ok(ApiResponse.success(dto)).build();
    }

    @POST
    @Path("/dj-settings/{profileId}")
    public Response saveDjSettings(@PathParam("profileId") Long profileId, DjSettingsDTO request, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.saveDjSettings(userProfile.id, request);
        return Response.ok(ApiResponse.success("DJ Mode settings updated")).build();
    }

    @POST
    @Path("/repeat/{profileId}")
    public Response toggleRepeat(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.toggleRepeat(userProfile.id);
        return Response.ok(ApiResponse.success("Repeat toggled")).build();
    }

    @POST
    @Path("/volume/{profileId}/{level}")
    public Response setVolume(@PathParam("profileId") Long profileId, @PathParam("level") float level, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.changeVolume(level, userProfile.id);
        return Response.ok(ApiResponse.success("Volume changed")).build();
    }

    @POST
    @Path("/position/{profileId}/{seconds}")
    public Response setPosition(@PathParam("profileId") Long profileId, @PathParam("seconds") double seconds, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        playbackController.setSeconds(seconds, userProfile.id);
        return Response.ok(ApiResponse.success("Position changed")).build();
    }

    @GET
    @Path("/crossfade/{profileId}")
    public Response getCrossfade(@PathParam("profileId") Long profileId, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        
        int crossfade = playbackController.getCrossfadeDuration(userProfile.id);
        return Response.ok(ApiResponse.success(crossfade)).build();
    }

    @POST
    @Path("/crossfade/{profileId}/{seconds}")
    public Response setCrossfade(@PathParam("profileId") Long profileId, @PathParam("seconds") int seconds, @Context HttpHeaders headers) {
        Profile userProfile = getUserProfile(headers);
        if (userProfile == null) return Response.status(401).build();
        
        playbackController.setCrossfadeDuration(seconds, userProfile.id);
        return Response.ok(ApiResponse.success("Crossfade set to " + seconds + " seconds")).build();
    }
}
