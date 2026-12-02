package Services;

import io.quarkus.runtime.StartupEvent;
import jakarta.annotation.Priority;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.event.Observes;
import jakarta.inject.Inject;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Clears persisted runtime state that a process restart makes false.
 *
 * <p>Music state already forces {@code playing=false} on its first load. Video
 * and Xtream do not: a video row could still claim to be playing (making the UI
 * and the activity board show a phantom stream), and Xtream rows could stay
 * {@code active} until the 60 s stale reaper closes them. This runs after the
 * single-instance guard and the schema migrations.
 *
 * <p>Each service opens its own transaction on its own persistence unit. The
 * two units must never be enlisted in one transaction (H2/JTA cannot associate
 * connections across them).
 */
@ApplicationScoped
public class BootReconciliation {

    private static final Logger LOG = LoggerFactory.getLogger(BootReconciliation.class);

    @Inject
    ProfileSessionStateService profileSessionStateService;

    @Inject
    XtreamSessionService xtreamSessionService;

    void onStart(@Observes @Priority(3000) StartupEvent event) {
        try {
            int videos = profileSessionStateService.resetRuntimeFlags();
            int xtream = xtreamSessionService.closeActiveOnStartup();
            LOG.info("Boot reconciliation: cleared {} video playback flags, closed {} Xtream sessions",
                    videos, xtream);
        } catch (RuntimeException e) {
            // Best effort: a reconciliation failure must not stop the app from
            // booting, but it must be visible.
            LOG.error("Boot reconciliation failed", e);
        }
    }
}
