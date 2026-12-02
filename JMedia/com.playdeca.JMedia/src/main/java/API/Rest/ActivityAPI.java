package API.Rest;

import API.ApiResponse;
import Services.ActivitySnapshotService;
import Services.AuthService;
import io.smallrye.common.annotation.Blocking;
import jakarta.inject.Inject;
import jakarta.ws.rs.GET;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;

/**
 * Admin activity snapshot: one read-only call with the live music/video/Xtream
 * sessions, connected logins, system metrics and transcoder state.
 */
@Blocking
@Path("/api/admin/activity")
@Produces(MediaType.APPLICATION_JSON)
public class ActivityAPI {

    @Inject
    ActivitySnapshotService snapshotService;

    @Inject
    AuthService authService;

    @GET
    public Response get(@Context HttpHeaders headers) {
        if (!authService.isAdmin(headers)) {
            return Response.status(Response.Status.FORBIDDEN).build();
        }
        return Response.ok(ApiResponse.success(snapshotService.snapshot())).build();
    }
}
