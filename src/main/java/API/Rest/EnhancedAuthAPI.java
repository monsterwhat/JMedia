package API.Rest;

import API.ApiResponse;
import Models.Settings.Session;
import Models.Settings.User;
import Services.AuthService;
import Services.BootstrapCredentials;
import Services.SessionService;
import Services.RateLimitService;
import Services.UserService;
import Utils.IpResolutionUtils;
import io.vertx.core.http.HttpServerRequest;
import jakarta.inject.Inject;
import jakarta.ws.rs.*;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.NewCookie;
import jakarta.ws.rs.core.Response;
import jakarta.ws.rs.core.UriInfo;
import jakarta.ws.rs.container.ContainerRequestContext;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import java.time.Instant;
import java.util.List;
import java.util.Map;

@Path("/api/auth")
@Produces(MediaType.APPLICATION_JSON)
public class EnhancedAuthAPI {
    
    @Inject
    AuthService authService;
    
    @Inject
    SessionService sessionService;
    
    @Inject
    RateLimitService rateLimitService;
    
    @Inject
    HttpServerRequest vertxRequest;
    
    @Inject
    Controllers.SetupController setupController;

    @Inject
    UserService userService;

    private static final org.slf4j.Logger LOGGER =
            org.slf4j.LoggerFactory.getLogger(EnhancedAuthAPI.class);

    @ConfigProperty(name = "jmedia.local-network-cidrs",
            defaultValue = "192.168.100.0/24,192.168.1.0/24,10.50.0.0/24,127.0.0.1/32,::1/128")
    List<String> localNetworkCidrs;

    @POST
    @Path("/login")
    @Consumes(MediaType.APPLICATION_JSON)
    public Response login(LoginRequest loginRequest, @Context UriInfo uriInfo, @Context ContainerRequestContext requestContext) {
        if (loginRequest == null || loginRequest.username == null || loginRequest.password == null) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error("Username and password are required"))
                    .build();
        }
        
        String ipAddress = IpResolutionUtils.getClientIp(requestContext, vertxRequest);
        String userAgent = requestContext != null ? requestContext.getHeaderString("User-Agent") : null;
        
        // 1. Check rate limit before authentication
        if (rateLimitService.isBlocked(ipAddress, loginRequest.username)) {
            return Response.status(429)
                    .entity(ApiResponse.error("Too many failed login attempts. Try again later."))
                    .build();
        }
        
        var authResult = authService.authenticate(loginRequest.username, loginRequest.password);
        
        if (authResult.isPresent()) {
            User user = authResult.get();
            
            // Clear rate limit on success
            rateLimitService.recordSuccessfulLogin(ipAddress, user.getUsername());
            
            // Create session
            Session session = sessionService.createSession(String.valueOf(user.id), user.getUsername(), ipAddress, userAgent);
            
            // Local network check for secure cookie bypass
            boolean isLocalNetwork = isLocalNetwork(ipAddress);
            
            // Skip Secure flag on local network (configured via jmedia.local-network-cidrs)
            NewCookie.Builder cookieBuilder = new NewCookie.Builder("JMEDIA_SESSION")
                    .value(session.sessionId)
                    .path("/")
                    .maxAge(604800)
                    .httpOnly(true)
                    .sameSite(NewCookie.SameSite.LAX)
                    .comment("JMedia authentication session");
            
            if (!isLocalNetwork) {
                cookieBuilder.secure(true);
            }
            
            NewCookie sessionCookie = cookieBuilder.build();
            
            boolean isAdmin = "admin".equals(user.getGroupName());
            boolean needsSetup = isAdmin && setupController.isFirstTimeSetup();
            
            return Response.ok()
                    .entity(ApiResponse.success(Map.of(
                        "message", "Login successful",
                        "needsSetup", needsSetup,
                        "mustChangePassword", user.isPasswordChangeRequired()
                    )))
                    .cookie(sessionCookie)
                    .build();
        }
        
        // 2. Record failed attempt
        rateLimitService.recordFailedAttempt(ipAddress, loginRequest.username);
        logFailedLoginAttempt(loginRequest.username, ipAddress, "Invalid credentials");
        
        return Response.status(Response.Status.UNAUTHORIZED)
                .entity(ApiResponse.error("Invalid username or password"))
                .build();
    }
    
    /**
     * Self-service password change. This is the one endpoint a user with a
     * bootstrap password can reach for anything other than reading their status,
     * and it is what clears the must-change flag enforced by JMediaAuthFilter.
     */
    @POST
    @Path("/change-password")
    @Consumes(MediaType.APPLICATION_JSON)
    public Response changePassword(ChangePasswordRequest request, @Context HttpHeaders headers) {
        if (request == null || request.currentPassword == null || request.newPassword == null) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error("Current and new password are required"))
                    .build();
        }

        if (headers.getCookies() == null || !headers.getCookies().containsKey("JMEDIA_SESSION")) {
            return Response.status(Response.Status.UNAUTHORIZED)
                    .entity(ApiResponse.error("Authentication required"))
                    .build();
        }

        String sessionId = headers.getCookies().get("JMEDIA_SESSION").getValue();
        Session session = Session.findBySessionId(sessionId);
        if (session == null || !session.active) {
            return Response.status(Response.Status.UNAUTHORIZED)
                    .entity(ApiResponse.error("Invalid or expired session"))
                    .build();
        }

        User user = User.find("username", session.username).firstResult();
        if (user == null) {
            LOGGER.warn("Password change requested for missing user '{}' (session {})", session.username, sessionId);
            return Response.status(Response.Status.UNAUTHORIZED)
                    .entity(ApiResponse.error("Invalid or expired session"))
                    .build();
        }

        if (!user.checkPassword(request.currentPassword)) {
            LOGGER.warn("Rejected password change for '{}': current password did not match", session.username);
            return Response.status(Response.Status.FORBIDDEN)
                    .entity(ApiResponse.error("Current password is incorrect"))
                    .build();
        }

        if (!BootstrapCredentials.meetsPolicy(request.newPassword)) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error(BootstrapCredentials.policyMessage()))
                    .build();
        }

        if (request.newPassword.equals(request.currentPassword)) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(ApiResponse.error("The new password must be different from the current one"))
                    .build();
        }

        if (!userService.changePassword(session.username, request.newPassword)) {
            return Response.status(Response.Status.CONFLICT)
                    .entity(ApiResponse.error("The account changed while the request was processed; sign in again"))
                    .build();
        }

        return Response.ok()
                .entity(ApiResponse.success(Map.of("message", "Password updated")))
                .build();
    }

    @POST
    @Path("/logout")
    public Response logout(@Context HttpHeaders headers) {        // Get session cookie from headers
        String sessionId = null;
        if (headers.getCookies() != null && headers.getCookies().containsKey("JMEDIA_SESSION")) {
            sessionId = headers.getCookies().get("JMEDIA_SESSION").getValue();
        }
        
        if (sessionId != null) {
            // Invalidate session
            sessionService.invalidateSession(sessionId);
        }
        
        // Clear session cookie
        NewCookie clearCookie = new NewCookie.Builder("JMEDIA_SESSION")
                .path("/")
                .maxAge(0)
                .httpOnly(true)
                .sameSite(NewCookie.SameSite.LAX)
                .build();
        
        return Response.ok()
                .entity("{\"data\":{\"message\":\"Logout successful\"}}")
                .type("application/json")
                .header("Clear-Site-Data", "\"cache\", \"cookies\", \"storage\", \"executionContexts\"")
                .cookie(clearCookie)
                .build();
    }
    
    @GET
    @Path("/status")
    public Response status(@Context HttpHeaders headers, @Context ContainerRequestContext requestContext) {
        String sessionId = null;
        if (headers.getCookies() != null && headers.getCookies().containsKey("JMEDIA_SESSION")) {
            sessionId = headers.getCookies().get("JMEDIA_SESSION").getValue();
        }
        
        if (sessionId == null) {
            return Response.ok()
                    .entity(ApiResponse.error("No active session"))
                    .build();
        }
        
        String ipAddress = IpResolutionUtils.getClientIp(requestContext, vertxRequest);
        
        if (sessionService.validateSession(sessionId, ipAddress)) {
            Session session = Session.findBySessionId(sessionId);
            return Response.ok()
                    .entity(ApiResponse.success(session))
                    .build();
        }
        
        return Response.status(Response.Status.UNAUTHORIZED)
                .entity(ApiResponse.error("Invalid or expired session"))
                .build();
    }
    
    @GET
    @Path("/current-user")
    public Response getCurrentUser(@Context HttpHeaders headers) {
        String sessionId = null;
        if (headers.getCookies() != null && headers.getCookies().containsKey("JMEDIA_SESSION")) {
            sessionId = headers.getCookies().get("JMEDIA_SESSION").getValue();
        }
        
        if (sessionId == null) {
            return Response.ok()
                    .entity(ApiResponse.success(Map.of("loggedIn", false)))
                    .build();
        }
        
        Session session = Session.findBySessionId(sessionId);
        if (session == null || !session.active) {
            return Response.ok()
                    .entity(ApiResponse.success(Map.of("loggedIn", false)))
                    .build();
        }
        
        // Get user info from database
        User user = User.find("username", session.username).firstResult();
        if (user == null) {
            return Response.ok()
                    .entity(ApiResponse.success(Map.of("loggedIn", false)))
                    .build();
        }
        
        boolean isAdmin = "admin".equals(user.getGroupName());
        
        return Response.ok()
                .entity(ApiResponse.success(Map.of(
                    "loggedIn", true,
                    "username", user.getUsername(),
                    "isAdmin", isAdmin,
                    "groupName", user.getGroupName() != null ? user.getGroupName() : ""
                )))
                .build();
    }
    
    @GET
    @Path("/is-admin")
    public Response isAdmin(@Context HttpHeaders headers) {
        String sessionId = null;
        if (headers.getCookies() != null && headers.getCookies().containsKey("JMEDIA_SESSION")) {
            sessionId = headers.getCookies().get("JMEDIA_SESSION").getValue();
        }
        
        if (sessionId == null) {
            return Response.ok()
                    .entity(ApiResponse.success(Map.of("isAdmin", false)))
                    .build();
        }
        
        Session session = Session.findBySessionId(sessionId);
        
        if (session == null || !session.active) {
            return Response.ok()
                    .entity(ApiResponse.success(Map.of("isAdmin", false)))
                    .build();
        }
        
        User user = User.find("username", session.username).firstResult();
        
        if (user == null) {
            return Response.ok()
                    .entity(ApiResponse.success(Map.of("isAdmin", false)))
                    .build();
        }
        
        boolean isAdmin = "admin".equals(user.getGroupName());
        
        return Response.ok()
                .entity(ApiResponse.success(Map.of("isAdmin", isAdmin)))
                .build();
    }
    
    private void logFailedLoginAttempt(String username, String ipAddress, String reason) {
        System.out.println("Failed login attempt for user '" + username + "' from IP " + ipAddress + " - " + reason);
    }
    
    private boolean isLocalNetwork(String ipAddress) {
        return IpResolutionUtils.isInAnyCidr(ipAddress, localNetworkCidrs);
    }
    
    public static class LoginRequest {
        public String username;
        public String password;
        public String redirectUrl;
    }

    public static class ChangePasswordRequest {
        public String currentPassword;
        public String newPassword;
    }
    
    public static class SessionInfo {
        public String sessionId;
        public String username;
        public String ipAddress;
        public Instant createdAt;
        public Instant lastActivity;
        public boolean active;
    }
}
