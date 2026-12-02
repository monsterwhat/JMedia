package API.WS;

import Controllers.DesktopController;
import Controllers.PlaybackController;
import Models.Music.PlaybackState;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.websocket.CloseReason;
import jakarta.websocket.EndpointConfig;
import jakarta.websocket.OnClose;
import jakarta.websocket.OnError;
import jakarta.websocket.OnMessage;
import jakarta.websocket.OnOpen;
import jakarta.websocket.PongMessage;
import jakarta.websocket.Session;
import jakarta.websocket.server.HandshakeRequest;
import jakarta.websocket.server.PathParam;
import jakarta.websocket.server.ServerEndpoint;
import io.quarkus.arc.Arc;
import io.quarkus.arc.ManagedContext;
import java.io.IOException;
import java.util.concurrent.CompletableFuture;
import org.slf4j.LoggerFactory;

@ServerEndpoint(value = "/api/music/ws/{profileId}", configurator = WebSocketAuthConfigurator.class)
@ApplicationScoped
public class MusicSocket {

    @Inject
    WebSocketManager webSocketManager;

    @Inject
    PlaybackController playbackController;

    @Inject
    DesktopController viewSession;

    @Inject
    WebSocketAuthService webSocketAuthService;

    private final ObjectMapper mapper = new ObjectMapper();

    /**
     * Dispatch on the common pool WITH an active CDI request context. WebSocket
     * threads carry no request context (unlike REST threads), so a
     * {@code @Transactional(NOT_SUPPORTED)} settings-DB read nested inside a
     * service JTA tx (ProfileService.findById, SettingsService.getActiveProfile)
     * SUSPENDS the tx and then fails with ContextNotActiveException when
     * acquireSession finds neither an active transaction nor a request context.
     * Activating the request context gives that suspended-tx fallback a
     * request-scoped Hibernate session, matching REST-thread behavior. No JTA tx
     * is opened here, so the dual-PU enlistment hazard (XAER_RMERR) stays avoided.
     */
    private void runAsync(Runnable task) {
        CompletableFuture.runAsync(() -> {
            ManagedContext requestContext = Arc.container().requestContext();
            requestContext.activate();
            try {
                task.run();
            } finally {
                requestContext.terminate();
            }
        }).exceptionally(ex -> { LoggerFactory.getLogger(getClass()).error("WebSocket async error", ex); return null; });
    }

    @OnOpen
    public void onOpen(Session session, EndpointConfig config, @PathParam("profileId") Long profileId) {
        HandshakeRequest handshake = (HandshakeRequest) config.getUserProperties()
                .get(WebSocketAuthConfigurator.HANDSHAKE_REQUEST_KEY);
        if (!webSocketAuthService.isAuthorized(handshake, profileId)) {
            try {
                session.close(new CloseReason(CloseReason.CloseCodes.VIOLATED_POLICY, "Profile access denied"));
            } catch (IOException ignored) {
            }
            return;
        }
        runAsync(() -> {
            String userAgent = WebSocketManager.handshakeHeader(handshake, "User-Agent");
            String forwarded = WebSocketManager.handshakeHeader(handshake, "X-Forwarded-For");
            String ip = (forwarded != null && !forwarded.isBlank())
                    ? forwarded.split(",")[0].trim()
                    : WebSocketManager.handshakeHeader(handshake, "X-Real-IP");
            webSocketManager.addSession(session, profileId, ip, userAgent);
            sendCurrentState(session, profileId);
            viewSession.clientConnected();
        });
    }

    @OnClose
    public void onClose(Session session) {
        runAsync(() -> {
            webSocketManager.removeSession(session);
            viewSession.clientDisconnected();
        });
    }

    @OnError
    public void onError(Session session, Throwable throwable) {
        System.err.println("[MusicSocket] Error in session " + session.getId() + ": " + throwable.getMessage());
        runAsync(() -> {
            webSocketManager.removeSession(session);
            viewSession.clientDisconnected();
        });
    }

    @OnMessage
    public void onMessage(Session session, String message) {
        // Any client message proves the socket is alive, even if it is only the
        // presence heartbeat rather than a command.
        webSocketManager.markMusicSessionAlive(session);
        runAsync(() -> {
            try {
                ObjectNode node = mapper.readValue(message, ObjectNode.class);
                String type = node.get("type").asText();
                JsonNode payload = node.get("payload");

                Long profileId = webSocketManager.getProfileIdForSession(session.getId());
                if (profileId == null) {
                    System.err.println("Profile ID not found for session: " + session.getId());
                    return; // Or handle error appropriately
                }

                switch (type) {
                    // SECURITY: Disabled until proper user-owns-profile validation is implemented
                    // Any authenticated user could hijack any profile's playback session
                    // case "setProfile":
                    //     Long newProfileId = payload.get("profileId").asLong();
                    //     webSocketManager.setSessionProfile(session, newProfileId);
                    //     sendCurrentState(session, newProfileId);
                    //     break;
                    case "seek":
                        double seekValue = payload.get("value").asDouble();
                        playbackController.setSeconds(seekValue, profileId);
                        break;
                    case "volume":
                        playbackController.changeVolume((float) payload.get("value").asDouble(), profileId);
                        break;
                    case "next":
                        playbackController.next(profileId);
                        break;
                }
            } catch (IOException e) {
                e.printStackTrace();
            }
        });
    }

    /** Presence pong: the client answered a server ping, so it is still listening. */
    @OnMessage
    public void onPong(PongMessage message, Session session) {
        webSocketManager.markMusicSessionAlive(session);
    }

    private void sendCurrentState(Session session, Long profileId) {
        PlaybackState state = playbackController.getState(profileId);
        if (state != null) {
            try {
                ObjectNode message = mapper.createObjectNode();
                message.put("type", "state");
                message.set("payload", mapper.valueToTree(state));
                session.getAsyncRemote().sendText(mapper.writeValueAsString(message));
            } catch (IOException e) {
                e.printStackTrace();
            }
        }
    }

    public void broadcastLibraryUpdate(Long profileId) {
        PlaybackState state = playbackController.getState(profileId);
        broadcastAll(state, profileId);
    }

    public void broadcastLibraryUpdateToAllProfiles() {
        webSocketManager.getAllActiveProfileIds().forEach(profileId -> {
            broadcastLibraryUpdate(profileId);
        });
    }

    public void broadcastAll(PlaybackState stateToBroadcast, Long profileId) {
        if (stateToBroadcast == null) {
            System.out.println("[MusicSocket] broadcastAll: stateToBroadcast is null, not broadcasting.");
            return;
        }

        try {
            ObjectNode message = mapper.createObjectNode();
            message.put("type", "state");
            message.set("payload", mapper.valueToTree(stateToBroadcast));
            webSocketManager.broadcastToMusicProfile(profileId, mapper.writeValueAsString(message));
        } catch (IOException e) {
            e.printStackTrace();
        }
    }

    public void broadcastHistoryUpdate(Long profileId) {
        try {
            ObjectNode message = mapper.createObjectNode();
            message.put("type", "history-update");
            message.put("profileId", profileId);
            String messageJson = mapper.writeValueAsString(message);
            System.out.println("[MusicSocket] Broadcasting history update for profile " + profileId + ": " + messageJson);
            webSocketManager.broadcastToMusicProfile(profileId, messageJson);
        } catch (IOException e) {
            e.printStackTrace();
        }
    }

}
