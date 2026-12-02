package API.Rest;

import API.ApiResponse;
import Services.VideoService;
import Services.VideoQueryService;
import Services.VideoHistoryService;
import Services.VideoStateService;
import Services.AuthService;
import Services.CollectionWatchProgressService;
import Models.Video.Video;
import Models.Video.VideoHistory;
import Models.Settings.Profile;
import Models.Video.VideoState;
import Models.Video.CollectionWatchProgress;
import Services.VideoSuggestionService;
import Services.TmdbCatalogService;
import Services.ExternalVideoService;
import io.quarkus.qute.Template;
import io.quarkus.qute.ValueResolver;
import io.quarkus.cache.CacheResult;
import io.smallrye.common.annotation.Blocking;
import jakarta.inject.Inject;
import jakarta.ws.rs.*;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;
import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.util.*;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Function;
import java.util.stream.Collectors;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import org.slf4j.Logger; 
import org.slf4j.LoggerFactory;

@Path("/api/video/ui")
@Produces(MediaType.TEXT_HTML)
public class VideoUiApi {

    private static final Logger LOG = LoggerFactory.getLogger(VideoUiApi.class);

    @Inject
    AuthService authService;

    @Inject
    VideoService videoService;

    @Inject
    VideoQueryService videoQueryService;

    @Inject
    private VideoHistoryService videoHistoryService;

    @Inject
    private VideoStateService videoStateService;

    @Inject
    CollectionWatchProgressService collectionWatchProgressService;

    @Inject
    Services.SettingsService settingsService;

    @Inject
    VideoSuggestionService videoSuggestionService;

    @Inject
    ExternalVideoService externalVideoService;

    @Inject
    Services.VideoMetadataService videoMetadataService;

    @Inject
    Services.TmdbCatalogService tmdbCatalogService;

    @Inject
    Services.SeasonLayoutService seasonLayoutService;

    @Inject
    java.util.concurrent.ExecutorService executor;

    // Guard against repeated IntroDB enrichment submits for the same video (re-render thrash)
    private final java.util.Set<Long> enrichmentTriggered = java.util.concurrent.ConcurrentHashMap.newKeySet();

    @Inject @io.quarkus.qute.Location("suggestionFragment.html")
    Template suggestionFragment;

    @Inject @io.quarkus.qute.Location("adminSuggestionsFragment.html")
    Template adminSuggestionsFragment;

    // Qute Templates
    @Inject @io.quarkus.qute.Location("movieListContent.html")
    Template movieListContent;
    @Inject @io.quarkus.qute.Location("seriesListContent.html")
    Template seriesListContent;
    @Inject @io.quarkus.qute.Location("seasonListContent.html")
    Template seasonListContent;
    @Inject @io.quarkus.qute.Location("episodeListContent.html")
    Template episodeListContent;
    @Inject @io.quarkus.qute.Location("folderEpisodesContent.html")
    Template folderEpisodesContent;
    @Inject @io.quarkus.qute.Location("requestsFragment.html")
    Template requestsFragment;
    @Inject @io.quarkus.qute.Location("optimizedHeroFragment.html")
    Template optimizedHeroFragment;
    @Inject @io.quarkus.qute.Location("detailsFragment.html")
    Template detailsFragment;
    @Inject @io.quarkus.qute.Location("playbackFragment.html")
    Template playbackFragment;
    @Inject @io.quarkus.qute.Location("playbackFragmentCinema.html")
    Template playbackFragmentCinema;
    @Inject @io.quarkus.qute.Location("videoHistoryFragment.html")
    Template videoHistoryFragment;
    @Inject @io.quarkus.qute.Location("videoWatchlistFragment.html")
    Template videoWatchlistFragment;
    @Inject @io.quarkus.qute.Location("adminVideoHistoryFragment.html")
    Template adminVideoHistoryFragment;
    @Inject @io.quarkus.qute.Location("movieItemsFragment.html")
    Template movieItemsFragment;
    @Inject @io.quarkus.qute.Location("seriesItemsFragment.html")
    Template seriesItemsFragment;
    @Inject @io.quarkus.qute.Location("historyItemsFragment.html")
    Template historyItemsFragment;
    @Inject @io.quarkus.qute.Location("adminHistoryItemsFragment.html")
    Template adminHistoryItemsFragment;
    @Inject @io.quarkus.qute.Location("watchlistItemsFragment.html")
    Template watchlistItemsFragment;
    @Inject @io.quarkus.qute.Location("subtitleTrackSelector.html")
    Template subtitleTrackSelector;
    @Inject @io.quarkus.qute.Location("subtitleSettingsComponent.html")
    Template subtitleSettingsComponent;
    @Inject @io.quarkus.qute.Location("liveChannelFragment.html")
    Template liveChannelFragment;
    @Inject @io.quarkus.qute.Location("liveChannelPlayerFragment.html")
    Template liveChannelPlayerFragment;
    @Inject @io.quarkus.qute.Location("now-playing.html")
    Template nowPlayingTemplate;
    @Inject @io.quarkus.qute.Location("now-playing-carousel.html")
    Template nowPlayingCarouselTemplate;

    private final ObjectMapper objectMapper = new ObjectMapper();

    // ==================== FRAGMENT ENDPOINTS ====================

    @GET
    @Path("/hero-fragment")
    @Blocking
    public String getHeroFragment() {
        try {
            List<Models.Video.Video> allVideos = Models.Video.Video.find("isActive = ?1 and type = ?2 order by dateAdded desc", true, "movie")
                .range(0, 99).list();
            LOG.info("Hero fragment: Total videos found: " + allVideos.size());
            
            List<Models.Video.Video> featured = allVideos.stream()
                    .filter(v -> "movie".equalsIgnoreCase(v.type))
                    .sorted((v1, v2) -> (v1.description != null ? 0 : 1) - (v2.description != null ? 0 : 1))
                    .limit(5)
                    .collect(Collectors.toList());
            
            LOG.info("Hero fragment: Using " + featured.size() + " featured videos");
            
            String renderedHero = optimizedHeroFragment
                    .data("featured", featured)
                    .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                    .data("json", (Function<Object, String>) this::toJson)
                    .render();
            
            return renderedHero;
        } catch (Exception e) {
            LOG.error("Error generating hero fragment", e);
            return "";
        }
    }

    @GET
    @Path("/optimized-carousels")
    @Blocking
    @CacheResult(cacheName = "optimized-carousels-cache")
    public String getOptimizedCarousels() {
        try {
            Map<String, Object> carouselData = getCarouselData();
            
            StringBuilder html = new StringBuilder("<div class='carousels-container' style='padding: 2rem 0;'>");
            
            List<Models.Video.Video> continueWatching = (List<Models.Video.Video>) carouselData.get("continueWatching");
            if (!continueWatching.isEmpty()) {
                html.append(createSimpleCarouselHTML("Continue Watching", continueWatching, "pi pi-replay", "#fdcb6e", "RESUME", "continue-watching-carousel"));
            }

            // Collection progress carousel
            {
                List<CollectionWatchProgress> collectionProgress = collectionWatchProgressService.getInProgress();
                if (!collectionProgress.isEmpty()) {
                    html.append(createCollectionCarouselHTML(collectionProgress));
                }
            }
            
            // Build Recently Updated carousel — merge regular and external entries sorted by date
            {
                List<Models.Video.Video> newReleases = (List<Models.Video.Video>) carouselData.get("newReleases");
                List<Models.Video.ExternalVideo> externalVideos = Models.Video.ExternalVideo.list("order by lastUpdated desc");
                // Build list of (html, timestamp) pairs
                List<Object[]> cardEntries = new ArrayList<>();
                for (Models.Video.Video v : newReleases) {
                    java.time.LocalDateTime ts = v.dateAdded != null ? v.dateAdded : java.time.LocalDateTime.MIN;
                    cardEntries.add(new Object[]{createSimpleCardHTML(v), ts});
                }
                for (Models.Video.ExternalVideo ev : externalVideos) {
                    java.time.LocalDateTime ts = ev.lastUpdated != null ? ev.lastUpdated : java.time.LocalDateTime.MIN;
                    cardEntries.add(new Object[]{createExternalCardHTML(ev), ts});
                }
                cardEntries.sort((a, b) -> ((java.time.LocalDateTime) b[1]).compareTo((java.time.LocalDateTime) a[1]));
                // Limit to 40 items
                if (cardEntries.size() > 40) cardEntries = cardEntries.subList(0, 40);

                StringBuilder carouselHtml = new StringBuilder();
                carouselHtml.append("<div class='streaming-carousel-section'>");
                carouselHtml.append("<div class='carousel-header'>");
                carouselHtml.append("<div class='carousel-title-section'>");
                carouselHtml.append("<i class='pi pi-clock' style='color: #48c774'></i>");
                carouselHtml.append("<h2 class='carousel-title'>Recently Updated</h2>");
                carouselHtml.append("<span class='carousel-badge'>UPDATED</span>");
                carouselHtml.append("</div>");
                carouselHtml.append("<div class='carousel-controls'>");
                carouselHtml.append("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('new-releases-carousel', 'left')\"><i class='pi pi-chevron-left'></i></button>");
                carouselHtml.append("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('new-releases-carousel', 'right')\"><i class='pi pi-chevron-right'></i></button>");
                carouselHtml.append("</div>");
                carouselHtml.append("</div>");
                carouselHtml.append("<div class='carousel-container'>");
                carouselHtml.append("<div class='streaming-carousel' id='new-releases-carousel'>");
                for (Object[] entry : cardEntries) {
                    carouselHtml.append((String) entry[0]);
                }
                carouselHtml.append("</div></div></div>");
                html.append(carouselHtml.toString());
            }

            List<Models.Video.Video> trending = (List<Models.Video.Video>) carouselData.get("trending");
            if (!trending.isEmpty()) {
                html.append(createSimpleCarouselHTML("Trending Now", trending, "pi pi-fire", "#ffa502", "TRENDING", "trending-carousel"));
            }
            
            html.append(createSimpleCarouselHTML("Movies", (List<Models.Video.Video>) carouselData.get("movies"), "pi pi-video", "#5f27cd", "MOVIES", "movies-carousel"));
            html.append(createSimpleCarouselHTML("TV Shows", (List<Models.Video.Video>) carouselData.get("tvShows"), "pi pi-desktop", "#00d2d3", "SERIES", "tv-shows-carousel"));
            
            html.append("</div>");
            return html.toString();
        } catch (Exception e) {
            LOG.error("Error getting optimized carousels", e);
            return "<div class='notification is-danger'>Failed to load carousels</div>";
        }
    }

    // ==================== CINEMA HOME FRAGMENT (SERVER-RENDERED) ====================

    @GET
    @Path("/cinema-home-fragment")
    @Blocking
    @CacheResult(cacheName = "cinema-home-cache")
    public String getCinemaHomeFragment() {
        try {
            long start = System.currentTimeMillis();

            // Data workflow — DB reads, continue-watching, seriesMap dedupe, series
            // enrichment, seriesCache proxy reads, v.genres / series.genres genre maps,
            // and hero-item building — runs inside ONE transaction in
            // VideoService.getCinemaHomeData(). Everything below is lazy-safe HTML
            // assembly from fully-initialized detached data.
            VideoService.CinemaHomeData data = videoService.getCinemaHomeData();
            List<Models.Video.Video> movies = data.movies;
            List<Models.Video.Video> episodes = data.episodes;
            List<Models.Video.Video> tvShows = data.tvShows;
            Map<String, Models.Video.Series> allSeriesByTitle = data.allSeriesByTitle;
            List<Models.Video.Video> trending = data.trending;
            List<Models.Video.Video> dedupedUpdates = data.recentlyUpdated;
            List<Models.Video.Video> recentlyAddedMovies = data.recentlyAddedMovies;
            List<Map.Entry<String, List<Models.Video.Video>>> movieGenreEntries = data.movieGenreEntries;
            List<Models.Video.Video> recentlyAddedShows = data.recentlyAddedShows;
            List<Map.Entry<String, List<Models.Video.Video>>> tvGenreEntries = data.tvGenreEntries;
            List<Map<String, Object>> heroItemsList = data.heroItemsList;

            // ----- BUILD HTML -----
            StringBuilder html = new StringBuilder();
            
            // Embedded hero data JSON for client-side hero rotation
            html.append("<script id=\"cinema-home-data\" type=\"application/json\">");
            html.append(toJson(heroItemsList));
            html.append("</script>");

            // Recently Updated
            if (!dedupedUpdates.isEmpty()) {
                html.append(createCinemaCarouselSection("Recently Updated", "recently-updated-carousel", "home", dedupedUpdates, false, allSeriesByTitle));
            }

            // Trending Now
            if (!trending.isEmpty()) {
                html.append(createCinemaCarouselSection("Trending Now", "trending-carousel", "home", trending, false, allSeriesByTitle));
            }

            // Movies
            List<Models.Video.Video> moviesSlice = movies.size() > 20 ? movies.subList(0, 20) : movies;
            if (!moviesSlice.isEmpty()) {
                html.append(createCinemaCarouselSection("Movies", "movies-carousel", "movies", moviesSlice, true, allSeriesByTitle));
            }

            // TV Shows
            if (!tvShows.isEmpty()) {
                html.append(createCinemaCarouselSection("TV Shows", "tvshows-carousel", "shows", tvShows, true, allSeriesByTitle));
            }

            // Recently Added Movies
            if (!recentlyAddedMovies.isEmpty()) {
                html.append(createCinemaCarouselSection("Recently Added Movies", "movies-recently-added-carousel", "movies", recentlyAddedMovies, false, allSeriesByTitle));
            }

            // Movie Genre Rows
            for (Map.Entry<String, List<Models.Video.Video>> e : movieGenreEntries) {
                String genre = e.getKey();
                String slug = genre.toLowerCase().replaceAll("[^a-z0-9]+", "-");
                String cid = "movies-genre-" + slug + "-carousel";
                List<Models.Video.Video> genreVids = e.getValue().size() > 20 ? e.getValue().subList(0, 20) : e.getValue();
                html.append(createCinemaCarouselSection(genre, cid, "movies", genreVids, false, allSeriesByTitle));
            }

            // Recently Added TV Shows
            if (!recentlyAddedShows.isEmpty()) {
                html.append(createCinemaCarouselSection("Recently Added TV Shows", "tvshows-recently-added-carousel", "shows", recentlyAddedShows, false, allSeriesByTitle));
            }

            // TV Show Genre Rows
            for (Map.Entry<String, List<Models.Video.Video>> e : tvGenreEntries) {
                String genre = e.getKey();
                String slug = genre.toLowerCase().replaceAll("[^a-z0-9]+", "-");
                String cid = "tvshows-genre-" + slug + "-carousel";
                List<Models.Video.Video> genreVids = e.getValue().size() > 20 ? e.getValue().subList(0, 20) : e.getValue();
                html.append(createCinemaCarouselSection(genre, cid, "shows", genreVids, false, allSeriesByTitle));
            }

            long elapsed = System.currentTimeMillis() - start;
            LOG.info("Cinema home fragment rendered in {}ms ({} movies, {} episodes)", elapsed, movies.size(), episodes.size());

            return html.toString();
        } catch (Exception e) {
            LOG.error("Error generating cinema home fragment", e);
            return "<script id=\"cinema-home-data\" type=\"application/json\">[]</script><div class='cinema-error' style='text-align:center;padding:3rem;color:rgba(255,255,255,0.5);'>Failed to load content</div>";
        }
    }

    /**
     * Creates a cinema-styled card (matching createCardHTML in cinema-mode.js).
     */
    private String createCinemaCardHTML(Models.Video.Video item, Map<String, Models.Video.Series> seriesByTitle) {
        boolean isEpisode = item.type != null && "episode".equalsIgnoreCase(item.type) && item.seriesTitle != null;
        String title = isEpisode ? item.seriesTitle
            : (item.title != null ? item.title : (item.seriesTitle != null ? item.seriesTitle : "Untitled"));
        String clickAction = isEpisode ? "openSeriesDetailFromCard" : "openDetailsFromCard";

        // Episode videos carry no rating/year of their own (fields default to 0.0) — resolve the series for fallbacks
        Models.Video.Series series = null;
        if (isEpisode && item.seriesTitle != null && seriesByTitle != null) {
            String seriesKey = item.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
            series = seriesByTitle.get(seriesKey);
        }

        double ratingValue = 0;
        String rating = "";
        if (item.imdbRating != null && item.imdbRating > 0) {
            ratingValue = item.imdbRating;
            rating = String.format("%.1f", ratingValue);
        } else if (item.tmdbRating != null && item.tmdbRating > 0) {
            ratingValue = item.tmdbRating;
            rating = String.format("%.1f", ratingValue);
        }
        String year = item.releaseYear != null ? String.valueOf(item.releaseYear) : "";
        if (series != null) {
            if (rating.isEmpty() && series.imdbRating != null && series.imdbRating > 0) {
                ratingValue = series.imdbRating;
                rating = String.format("%.1f", ratingValue);
            }
            if (rating.isEmpty() && series.tmdbRating != null && series.tmdbRating > 0) {
                ratingValue = series.tmdbRating;
                rating = String.format("%.1f", ratingValue);
            }
            if (year.isEmpty() && series.releaseYear != null) {
                year = String.valueOf(series.releaseYear);
            }
        }
        String starColor = rating.isEmpty() ? "" : ratingColor(ratingValue);
        String seriesTitleAttr = isEpisode 
            ? " data-series-title=\"" + urlEncode(item.seriesTitle != null ? item.seriesTitle : "") + "\""
            : "";

        String imgSrc;
        if (isEpisode) {
            Long seriesId = series != null ? series.id : null;
            imgSrc = seriesId != null
                ? "/api/series/" + seriesId + "/poster"
                : "/api/video/thumbnail/" + item.id;
        } else {
            imgSrc = "/api/video/thumbnail/" + item.id;
        }

        return "<div class=\"cinema-card\" data-video-id=\"" + item.id 
            + "\" data-type=\"" + (item.type != null ? escapeHtml(item.type) : "movie")
            + "\" data-title=\"" + escapeHtml(title)
            + "\" data-click=\"" + clickAction + "\""
            + seriesTitleAttr + ">"
            + "<div class=\"cinema-card-poster\">"
            + "<img src=\"" + imgSrc + "\" srcset=\"" + srcsetFor(imgSrc) + "\" sizes=\"(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px\" alt=\"" + escapeHtml(title) + "\" loading=\"lazy\" onerror=\"this.src='/logo.png'\">"
            + "<div class=\"cinema-card-play-overlay\">"
            + "<div class=\"cinema-card-play-icon\"><i class=\"fa-solid fa-play\"></i></div>"
            + "</div></div>"
            + "<div class=\"cinema-card-title\">" + escapeHtml(title) + "</div>"
            + "<div class=\"cinema-card-meta\">"
            + "<span class=\"cinema-card-meta-text\"><i class=\"fa-solid fa-star\" style=\"font-size: 0.7rem;"
            + (starColor.isEmpty() ? "" : " color: " + starColor + ";") + "\"></i> "
            + "<span style=\"color:" + (starColor.isEmpty() ? "inherit" : starColor) + "\">" + escapeHtml(rating) + "</span>"
            + " " + escapeHtml(year) + "</span>"
            + "</div></div>";
    }

    private String ratingColor(double rating) {
        if (rating < 5.0) return "#ff4d4f";
        if (rating < 7.0) return "#ff8c00";
        if (rating < 8.0) return "#46d369";
        if (rating < 9.0) return "#4fc3f7";
        return "#ffd700";
    }

    /**
     * Creates a continue-watching card with progress bar.
     */
    private String createCinemaCWCardHTML(Models.Video.Video item) {
        String title = item.title != null ? item.title : (item.seriesTitle != null ? item.seriesTitle : "Untitled");
        boolean isEpisode = item.type != null && "episode".equalsIgnoreCase(item.type);
        String meta;
        if (isEpisode) {
            String sn = item.seasonNumber != null ? String.valueOf(item.seasonNumber) : "1";
            String en = item.episodeNumber != null ? String.valueOf(item.episodeNumber) : "1";
            String remaining = "";
            if (item.duration != null && item.watchProgressPercent != null) {
                int secs = item.getDurationSeconds();
                int remainingSecs = (int) (secs * (1.0 - item.watchProgressPercent / 100.0));
                remaining = " - " + formatDuration(remainingSecs) + " left";
            }
            meta = "S" + sn + " E" + en + remaining;
        } else {
            meta = item.releaseYear != null ? String.valueOf(item.releaseYear) : "";
        }
        int progress = item.watchProgressPercent != null ? Math.min(100, Math.max(0, item.watchProgressPercent)) : 0;
        String encodedSeries = item.seriesTitle != null ? urlEncode(item.seriesTitle) : "";
        String cwType = item.type != null ? item.type : "movie";

        return "<div class=\"cw-card\" data-cw-id=\"" + item.id 
            + "\" data-cw-type=\"" + cwType
            + "\" data-cw-series=\"" + encodedSeries
            + "\" data-click=\"playContinueWatchingFromCard\">"
            + "<div class=\"cw-card-img-wrap\">"
            + "<img src=\"/api/video/backdrop/" + item.id + "\" alt=\"" + escapeHtml(title) + "\" loading=\"lazy\">"
            + "<div class=\"cw-play-overlay\">"
            + "<button class=\"cw-play-btn\" data-click=\"playContinueWatchingFromCard\" data-cw-id=\"" + item.id 
            + "\" data-cw-type=\"" + cwType 
            + "\" data-cw-series=\"" + encodedSeries 
            + "\" data-stop-propagation><i class=\"fa-solid fa-play\"></i></button>"
            + "</div>"
            + "<button class=\"cw-remove-btn\" onclick=\"event.stopPropagation(); removeContinueWatching(" + item.id + ")\" title=\"Remove\">"
            + "<i class=\"fa-solid fa-xmark\"></i></button>"
            + "<div class=\"cw-progress-bar\"><div class=\"cw-progress-fill\" style=\"width: " + progress + "%\"></div></div>"
            + "</div>"
            + "<div class=\"cw-card-info\">"
            + "<div class=\"cw-card-title\">" + escapeHtml(title) + "</div>"
            + "<div class=\"cw-card-meta\">" + escapeHtml(meta) + "</div>"
            + "</div></div>";
    }

    /**
     * Creates a cinema-styled carousel section with header and arrows.
     */
    private String createCinemaCarouselSection(String title, String carouselId, String category, List<Models.Video.Video> items, boolean isMainSection, Map<String, Models.Video.Series> seriesByTitle) {
        if (items == null || items.isEmpty()) return "";
        StringBuilder html = new StringBuilder();
        html.append("<section class=\"cinema-section\" data-category=\"").append(escapeHtml(category)).append("\">");
        html.append("<div class=\"cinema-section-header\">");
        html.append("<h2 class=\"cinema-section-title\">").append(escapeHtml(title)).append("</h2>");
        if (isMainSection && ("movies".equals(category) || "shows".equals(category))) {
            String mode = "movies".equals(category) ? "movies" : "tvshows";
            html.append("<div style=\"margin-left:auto;display:flex;align-items:center;gap:1rem;\">");
            html.append("<div id=\"").append(mode).append("-sort-controls\" style=\"display:none;gap:0.75rem;align-items:center;\">");
            html.append("<button data-sort=\"title\" data-click=\"sortShowAll:title\" style=\"font-size:0.75rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:rgba(255,255,255,0.6);\">Name</button>");
            html.append("<button data-sort=\"dateAdded\" data-click=\"sortShowAll:dateAdded\" style=\"font-size:0.75rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:white;\">Date Added</button>");
            html.append("<button data-sort=\"lastWatched\" data-click=\"sortShowAll:lastWatched\" style=\"font-size:0.75rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:rgba(255,255,255,0.6);\">Recently Watched</button>");
            html.append("</div>");
            html.append("<button id=\"").append(mode).append("-show-all-btn\" data-click=\"toggleShowAll:").append(mode).append("\" style=\"font-size:0.85rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:rgba(255,255,255,0.6);display:none;\">Show All</button>");
            html.append("</div>");
        }
        html.append("</div>");
        html.append("<div class=\"cinema-carousel-wrapper\">");
        html.append("<button class=\"cinema-carousel-arrow cinema-carousel-arrow-left\" data-carousel=\"").append(carouselId).append("\"><i class=\"fa-solid fa-chevron-left\"></i></button>");
        html.append("<div class=\"cinema-carousel scrollbar-hide\" id=\"").append(carouselId).append("\">");
        for (Models.Video.Video item : items) {
            html.append(createCinemaCardHTML(item, seriesByTitle));
        }
        html.append("</div>");
        html.append("<button class=\"cinema-carousel-arrow cinema-carousel-arrow-right\" data-carousel=\"").append(carouselId).append("\"><i class=\"fa-solid fa-chevron-right\"></i></button>");
        html.append("</div></section>");
        return html.toString();
    }

    /**
     * Creates a continue-watching section with progress-bar cards.
     */
    private String createCinemaCWSection(List<Models.Video.Video> items) {
        if (items == null || items.isEmpty()) return "";
        StringBuilder html = new StringBuilder();
        html.append("<section class=\"cinema-section\" data-category=\"home\">");
        html.append("<div class=\"cinema-section-header\">");
        html.append("<h2 class=\"cinema-section-title\">Continue Watching</h2>");
        html.append("</div>");
        html.append("<div class=\"cinema-carousel-wrapper\">");
        html.append("<button class=\"cinema-carousel-arrow cinema-carousel-arrow-left\" data-carousel=\"continue-watching-carousel\"><i class=\"fa-solid fa-chevron-left\"></i></button>");
        html.append("<div class=\"cinema-carousel scrollbar-hide\" id=\"continue-watching-carousel\">");
        for (Models.Video.Video item : items) {
            html.append(createCinemaCWCardHTML(item));
        }
        html.append("</div>");
        html.append("<button class=\"cinema-carousel-arrow cinema-carousel-arrow-right\" data-carousel=\"continue-watching-carousel\"><i class=\"fa-solid fa-chevron-right\"></i></button>");
        html.append("</div></section>");
        return html.toString();
    }

    private String urlEncode(String s) {
        if (s == null) return "";
        try {
            return URLEncoder.encode(s, StandardCharsets.UTF_8).replace("+", "%20");
        } catch (Exception e) {
            return s;
        }
    }

    @GET
    @Path("/movies-fragment")
    @Blocking
    public String getMoviesFragment(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("sortBy") @DefaultValue("dateAdded") String sortBy,
            @QueryParam("sortDirection") @DefaultValue("desc") String sortDirection,
            @QueryParam("search") String search) {

        VideoQueryService.PaginatedVideos paginatedVideos = videoQueryService.findPaginatedByMediaType("movie", page, limit, sortBy, sortDirection, search);

        List<Models.Video.ExternalVideo> externalMovies;
        if (search != null && !search.trim().isEmpty()) {
            String s = "%" + search.toLowerCase() + "%";
            externalMovies = Models.Video.ExternalVideo.list("entryType = ?1 and LOWER(title) like ?2",
                    Models.ExistingVideo.MOVIE, s);
        } else {
            externalMovies = Models.Video.ExternalVideo.list("entryType = ?1", Models.ExistingVideo.MOVIE);
        }

        long totalItems = paginatedVideos.totalCount + externalMovies.size();
        int totalPages = (int) Math.ceil((double) totalItems / limit);

        // Enrich movies with per-profile progress (batch)
        Map<Long, Models.Video.VideoState> movieStates = videoStateService.getOrCreateBatch(paginatedVideos.videos);
        for (Models.Video.Video movie : paginatedVideos.videos) {
            Models.Video.VideoState vs = movieStates.get(movie.id);
            if (vs != null) {
                movie.watchProgress = vs.watchProgress;
                movie.watchProgressPercent = vs.watchProgress != null ? (int) Math.round(vs.watchProgress * 100) : 0;
                movie.watched = vs.watched;
            }
        }

        boolean hasMore = page < totalPages;
        int nextPage = page + 1;

        return movieListContent
                .data("movies", paginatedVideos.videos)
                .data("externalMovies", externalMovies)
                .data("currentPage", page)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("sortBy", sortBy)
                .data("sortDirection", sortDirection)
                .data("search", search)
                .data("totalItems", totalItems)
                .data("totalPages", totalPages)
                .data("pageNumbers", getPaginationNumbers(page, totalPages))
                .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                .render();
    }

    @GET
    @Path("/movies-fragment-more")
    @Blocking
    public String getMoviesFragmentMore(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("sortBy") @DefaultValue("dateAdded") String sortBy,
            @QueryParam("sortDirection") @DefaultValue("desc") String sortDirection,
            @QueryParam("search") String search) {

        VideoQueryService.PaginatedVideos paginatedVideos = videoQueryService.findPaginatedByMediaType("movie", page, limit, sortBy, sortDirection, search);

        List<Models.Video.ExternalVideo> externalMovies;
        if (search != null && !search.trim().isEmpty()) {
            String s = "%" + search.toLowerCase() + "%";
            externalMovies = Models.Video.ExternalVideo.list("entryType = ?1 and LOWER(title) like ?2",
                    Models.ExistingVideo.MOVIE, s);
        } else {
            externalMovies = Models.Video.ExternalVideo.list("entryType = ?1", Models.ExistingVideo.MOVIE);
        }

        long totalItems = paginatedVideos.totalCount + externalMovies.size();
        int totalPages = (int) Math.ceil((double) totalItems / limit);
        boolean hasMore = page < totalPages;
        int nextPage = page + 1;

        // Enrich movies with per-profile progress (batch)
        Map<Long, Models.Video.VideoState> movieStates = videoStateService.getOrCreateBatch(paginatedVideos.videos);
        for (Models.Video.Video movie : paginatedVideos.videos) {
            Models.Video.VideoState vs = movieStates.get(movie.id);
            if (vs != null) {
                movie.watchProgress = vs.watchProgress;
                movie.watchProgressPercent = vs.watchProgress != null ? (int) Math.round(vs.watchProgress * 100) : 0;
                movie.watched = vs.watched;
            }
        }

        return movieItemsFragment
                .data("movies", paginatedVideos.videos)
                .data("externalMovies", externalMovies)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("sortBy", sortBy)
                .data("sortDirection", sortDirection)
                .data("search", search)
                .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                .render();
    }

    @GET
    @Path("/shows-fragment")
    @Blocking
    public String getSeriesFragment(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
@QueryParam("sortBy") @DefaultValue("dateAdded") String sortBy,
@QueryParam("sortDirection") @DefaultValue("desc") String sortDirection,
            @QueryParam("search") String search) {
        
        VideoQueryService.PaginatedSeries paginatedSeries = videoQueryService.findPaginatedSeriesTitles(page, limit, sortBy, sortDirection, search);
        
        if (paginatedSeries.titles.isEmpty()) {
            String emptyState = "<div class='library-header'><h1 class='library-title'>TV Shows</h1></div>";
            if (search != null && !search.isEmpty()) {
                emptyState += "<div class='carousel-empty-state'><i class='pi pi-search'></i><h3>No results for \"" + escapeHtml(search) + "\"</h3><p>Try a different search term.</p></div>";
            } else {
                emptyState += "<div class='carousel-empty-state'><i class='pi pi-desktop'></i><h3>No shows found</h3><p>Try scanning your library or check if your episodes have series titles.</p></div>";
            }
            return emptyState;
        }

        int totalItems = (int) paginatedSeries.totalCount;
        int totalPages = (int) Math.ceil((double) totalItems / limit);
        
        List<Models.Video.Video> allEpisodes = videoService.findEpisodes();
        if (allEpisodes.isEmpty()) {
            allEpisodes = Models.Video.Video.<Models.Video.Video>listAll().stream()
                    .filter(v -> v.type != null && v.type.equalsIgnoreCase("episode")
                            && (v.contentType == null || "episode".equalsIgnoreCase(v.contentType)))
                    .collect(Collectors.toList());
        }

        List<SeriesTitleEntry> entries = new ArrayList<>();
        for (String title : paginatedSeries.titles) {
            final String currentTitle = title;
            Models.Video.Video sample = allEpisodes.stream()
                    .filter(v -> currentTitle.equalsIgnoreCase(v.seriesTitle))
                    .findFirst().orElse(null);
            
            if (sample != null) {
                entries.add(new SeriesTitleEntry(
                    title, 
                    URLEncoder.encode(title, StandardCharsets.UTF_8).replace("+", "%20"),
                    "series-" + Math.abs(title.hashCode()),
                    sample.id
                ));
            }
        }

        // Merge external series titles
        List<String> externalSeriesTitles = externalVideoService.findAllSeriesTitles();
        Set<String> existingTitles = entries.stream().map(e -> e.rawTitle().toLowerCase()).collect(Collectors.toSet());
        for (String extTitle : externalSeriesTitles) {
            if (existingTitles.contains(extTitle.toLowerCase())) continue;
            if (search != null && !search.trim().isEmpty()) {
                if (!extTitle.toLowerCase().contains(search.toLowerCase())) continue;
            }
            entries.add(new SeriesTitleEntry(
                extTitle,
                URLEncoder.encode(extTitle, StandardCharsets.UTF_8).replace("+", "%20"),
                "series-ext-" + Math.abs(extTitle.hashCode()),
                null // no sample video ID for external series
            ));
        }

        // Compute per-show watch progress using batch state loading
        Map<String, SeriesProgress> showProgress = new HashMap<>();
        Map<String, List<Models.Video.Video>> episodesBySeries = allEpisodes.stream()
                .filter(v -> v.seriesTitle != null)
                .collect(Collectors.groupingBy(v -> v.seriesTitle.toLowerCase()));
        Map<Long, Models.Video.VideoState> allStates = videoStateService.getOrCreateBatch(allEpisodes);
        for (SeriesTitleEntry entry : entries) {
            String key = entry.rawTitle().toLowerCase();
            List<Models.Video.Video> seriesEps = episodesBySeries.getOrDefault(key, Collections.emptyList());
            int total = seriesEps.size();
            int watched = 0;
            for (Models.Video.Video ep : seriesEps) {
                Models.Video.VideoState vs = allStates.get(ep.id);
                if (vs != null && Boolean.TRUE.equals(vs.watched)) {
                    watched++;
                }
            }
            showProgress.put(entry.rawTitle(), new SeriesProgress(watched, total));
        }

        boolean hasMore = page < totalPages;
        int nextPage = page + 1;

        return seriesListContent
                .data("series", entries)
                .data("showProgress", showProgress)
                .data("currentPage", page)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("sortBy", sortBy)
                .data("sortDirection", sortDirection)
                .data("search", search)
                .data("totalItems", totalItems)
                .data("totalPages", totalPages)
                .render();
    }

    @GET
    @Path("/shows-fragment-more")
    @Blocking
    public String getSeriesFragmentMore(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("sortBy") @DefaultValue("dateAdded") String sortBy,
            @QueryParam("sortDirection") @DefaultValue("desc") String sortDirection,
            @QueryParam("search") String search) {

        VideoQueryService.PaginatedSeries paginatedSeries = videoQueryService.findPaginatedSeriesTitles(page, limit, sortBy, sortDirection, search);

        if (paginatedSeries.titles.isEmpty()) {
            return "";
        }

        int totalItems = (int) paginatedSeries.totalCount;
        int totalPages = (int) Math.ceil((double) totalItems / limit);
        boolean hasMore = page < totalPages;
        int nextPage = page + 1;

        List<Models.Video.Video> allEpisodes = videoService.findEpisodes();
        if (allEpisodes.isEmpty()) {
            allEpisodes = Models.Video.Video.<Models.Video.Video>listAll().stream()
                    .filter(v -> v.type != null && v.type.equalsIgnoreCase("episode")
                            && (v.contentType == null || "episode".equalsIgnoreCase(v.contentType)))
                    .collect(Collectors.toList());
        }

        List<SeriesTitleEntry> entries = new ArrayList<>();
        for (String title : paginatedSeries.titles) {
            final String currentTitle = title;
            Models.Video.Video sample = allEpisodes.stream()
                    .filter(v -> currentTitle.equalsIgnoreCase(v.seriesTitle))
                    .findFirst().orElse(null);

            if (sample != null) {
                entries.add(new SeriesTitleEntry(
                    title,
                    URLEncoder.encode(title, StandardCharsets.UTF_8).replace("+", "%20"),
                    "series-" + Math.abs(title.hashCode()),
                    sample.id
                ));
            }
        }

        // Merge external series titles
        List<String> externalSeriesTitles = externalVideoService.findAllSeriesTitles();
        Set<String> existingTitles = entries.stream().map(e -> e.rawTitle().toLowerCase()).collect(Collectors.toSet());
        for (String extTitle : externalSeriesTitles) {
            if (existingTitles.contains(extTitle.toLowerCase())) continue;
            if (search != null && !search.trim().isEmpty()) {
                if (!extTitle.toLowerCase().contains(search.toLowerCase())) continue;
            }
            entries.add(new SeriesTitleEntry(
                extTitle,
                URLEncoder.encode(extTitle, StandardCharsets.UTF_8).replace("+", "%20"),
                "series-ext-" + Math.abs(extTitle.hashCode()),
                null
            ));
        }

        // Compute per-show watch progress
        Map<String, SeriesProgress> showProgress = new HashMap<>();
        Map<String, List<Models.Video.Video>> episodesBySeries = allEpisodes.stream()
                .filter(v -> v.seriesTitle != null)
                .collect(Collectors.groupingBy(v -> v.seriesTitle.toLowerCase()));
        Map<Long, Models.Video.VideoState> allStates = videoStateService.getOrCreateBatch(allEpisodes);
        for (SeriesTitleEntry entry : entries) {
            String key = entry.rawTitle().toLowerCase();
            List<Models.Video.Video> seriesEps = episodesBySeries.getOrDefault(key, Collections.emptyList());
            int total = seriesEps.size();
            int watched = 0;
            for (Models.Video.Video ep : seriesEps) {
                Models.Video.VideoState vs = allStates.get(ep.id);
                if (vs != null && Boolean.TRUE.equals(vs.watched)) {
                    watched++;
                }
            }
            showProgress.put(entry.rawTitle(), new SeriesProgress(watched, total));
        }

        return seriesItemsFragment
                .data("series", entries)
                .data("showProgress", showProgress)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("sortBy", sortBy)
                .data("sortDirection", sortDirection)
                .data("search", search)
                .render();
    }

    @GET
    @Path("/shows/{seriesTitle}/seasons-fragment")
    @Blocking
    public String getSeasonsFragment(@PathParam("seriesTitle") String seriesTitle) {
        try {
            // Path parameters are often not decoded automatically in all JAX-RS configurations
            String decodedTitle = java.net.URLDecoder.decode(seriesTitle, StandardCharsets.UTF_8);
            List<Models.Video.Video> seriesEpisodes = videoService.findEpisodesForSeries(decodedTitle);
            
            // Case-insensitive fallback
            if (seriesEpisodes.isEmpty()) {
                seriesEpisodes = Models.Video.Video.<Models.Video.Video>listAll().stream()
                    .filter(v -> v.type != null && v.type.equalsIgnoreCase("episode") && 
                            (v.contentType == null || "episode".equalsIgnoreCase(v.contentType)) &&
                            decodedTitle.equalsIgnoreCase(v.seriesTitle))
                    .collect(Collectors.toList());
            }

            // Fire-and-forget background enrichment for the series (case-insensitive lookup)
            if (decodedTitle != null && !decodedTitle.isBlank()) {
                try {
                    Models.Video.Series series = Models.Video.Series.find("lower(title) = lower(?1)", decodedTitle).firstResult();
                    if (series != null && series.id != null) {
                        videoMetadataService.enrichSeriesTextMetadataAsync(series.id);
                    }
                } catch (Exception e) {
                    LOG.debug("Could not trigger async enrichment for series '{}': {}", decodedTitle, e.getMessage());
                }
            }

            // Split into regular episodes (season-anchored, plain "episode" content type)
            // and extras/specials (null season OR non-episode content type).
            // Season-anchored specials (e.g. S10X01 -> season=10, episode=0, contentType="special")
            // are grouped into the extras section so they don't inflate the season card
            // count or appear in the regular episode list.
            List<Models.Video.Video> normalEpisodes = seriesEpisodes.stream()
                    .filter(v -> v.seasonNumber != null
                            && (v.contentType == null || "episode".equalsIgnoreCase(v.contentType)))
                    .collect(Collectors.toList());
            List<Models.Video.Video> noSeasonEpisodes = seriesEpisodes.stream()
                    .filter(v -> v.seasonNumber == null
                            || (v.contentType != null && !"episode".equalsIgnoreCase(v.contentType)))
                    .collect(Collectors.toList());

            // Display seasons come from metadata when it can describe this run, so a
            // release split across four folders still shows as one season. Files and
            // folder names are never rewritten; only the grouping here changes.
            Services.SeasonLayoutService.Layout layout =
                    seasonLayoutService.resolve(decodedTitle, normalEpisodes);

            // OVA/OAD seasons carry a suffix and stay their own cards.
            Map<String, List<Models.Video.Video>> suffixGroups = new LinkedHashMap<>();
            for (Models.Video.Video ep : normalEpisodes) {
                if (ep.seasonSuffix != null && !ep.seasonSuffix.isBlank()) {
                    String key = ep.seasonNumber + "|" + ep.seasonSuffix;
                    suffixGroups.computeIfAbsent(key, k -> new ArrayList<>()).add(ep);
                }
            }

            // Batch load video states for all normal episodes
            Map<Long, Models.Video.VideoState> seasonStates = videoStateService.getOrCreateBatch(normalEpisodes);

            // Expected episode counts from TMDb: lets a season card say
            // "2 of 10 available" and adds seasons the library does not have.
            Map<Integer, Integer> expectedCounts = new HashMap<>();
            List<Integer> catalogSeasonNumbers = new ArrayList<>();
            try {
                Models.Video.Series series = Models.Video.Series
                        .find("lower(title) = lower(?1)", decodedTitle).firstResult();
                if (series != null && series.tmdbId != null) {
                    TmdbCatalogService.CatalogShow show = tmdbCatalogService.getShow(series.tmdbId);
                    if (show != null) {
                        expectedCounts.putAll(show.counts());
                        catalogSeasonNumbers.addAll(show.seasons());
                    }
                }
            } catch (RuntimeException e) {
                LOG.debug("TMDb season list failed for '{}': {}", decodedTitle, e.getMessage());
            }

            // A complete run stored under different season boundaries than TMDb
            // (e.g. 58/78/12 locally vs 62/74/12 on TMDb) must not show the
            // "N of M available" hint: those episodes are in the next local
            // season, not missing. Compare absolute totals once here.
            long localEpisodeTotal = normalEpisodes.stream()
                    .filter(v -> v.seasonNumber != null && v.seasonNumber > 0
                            && v.episodeNumber != null && v.episodeNumber > 0)
                    .map(v -> (long) v.seasonNumber * 1000 + v.episodeNumber)
                    .distinct()
                    .count();
            long catalogueEpisodeTotal = expectedCounts.entrySet().stream()
                    .filter(e -> e.getKey() != null && e.getKey() > 0 && e.getValue() != null)
                    .mapToLong(Map.Entry::getValue)
                    .sum();
            boolean completeRun = isCompleteRun(localEpisodeTotal, catalogueEpisodeTotal);

            List<SeasonEntry> seasons = new ArrayList<>();
            for (Map.Entry<Integer, List<Models.Video.Video>> entry : layout.seasons.entrySet()) {
                int sn = entry.getKey();
                List<Models.Video.Video> group = entry.getValue();
                Models.Video.Video sample = group.isEmpty() ? null : group.get(0);

                String displayName;
                if (sn == 0) {
                    displayName = (sample != null && sample.seasonName != null) ? sample.seasonName : "Specials";
                } else if (sample != null && sample.seasonName != null) {
                    displayName = sample.seasonName;
                } else {
                    displayName = "Season " + sn;
                }

                // Compute progress for THIS group only
                int total = 0;
                int watched = 0;
                for (Models.Video.Video ep : group) {
                    total++;
                    Models.Video.VideoState vs = seasonStates.get(ep.id);
                    if (vs != null && Boolean.TRUE.equals(vs.watched)) {
                        watched++;
                    }
                }

                int expected = completeRun ? total : layout.expected.getOrDefault(sn, total);
                seasons.add(new SeasonEntry(sn, sample != null ? sample.id : null,
                        displayName, null, watched, total, expected));
            }
            for (Map.Entry<String, List<Models.Video.Video>> entry : suffixGroups.entrySet()) {
                String[] parts = entry.getKey().split("\\|", 2);
                int sn = Integer.parseInt(parts[0]);
                String suffix = parts[1];
                List<Models.Video.Video> group = entry.getValue();
                Models.Video.Video sample = group.get(0);
                int total = group.size();
                int watched = 0;
                for (Models.Video.Video ep : group) {
                    Models.Video.VideoState vs = seasonStates.get(ep.id);
                    if (vs != null && Boolean.TRUE.equals(vs.watched)) {
                        watched++;
                    }
                }
                String displayName = sample.seasonName != null
                        ? sample.seasonName : ("Season " + sn + " " + suffix);
                seasons.add(new SeasonEntry(sn, sample.id, displayName, suffix, watched, total,
                        completeRun ? total : expectedCounts.getOrDefault(sn, total)));
            }

            // Merge external season numbers (no way to know suffix from external service, so add as separate card)
            // When the library is a complete run, the extra season cards would be false
            // positives caused only by a different split, so they are skipped.
            if (!completeRun) {
                List<Integer> externalSeasonNumbers = externalVideoService.findSeasonNumbersForSeries(decodedTitle);
                Set<Integer> existingSeasonNums = seasons.stream().map(s -> s.seasonNumber()).collect(Collectors.toSet());
                for (Integer extSn : externalSeasonNumbers) {
                    if (!existingSeasonNums.contains(extSn)) {
                        seasons.add(new SeasonEntry(extSn, null, "Season " + extSn, null, 0, 0,
                                expectedCounts.getOrDefault(extSn, 0)));
                    }
                }
                // Seasons TMDb knows but the library has no file for (including specials).
                for (Integer sn : catalogSeasonNumbers) {
                    if (!existingSeasonNums.contains(sn)) {
                        seasons.add(new SeasonEntry(sn, null,
                                sn == 0 ? "Specials" : "Season " + sn, null, 0, 0,
                                expectedCounts.getOrDefault(sn, 0)));
                    }
                }
            }
            seasons.sort(Comparator.comparingInt((SeasonEntry s) ->
                    s.seasonNumber() == 0 ? Integer.MAX_VALUE : s.seasonNumber()));

            // Group null-season episodes by contentType
            Map<String, List<Models.Video.Video>> extrasContentTypes = noSeasonEpisodes.stream()
                    .collect(Collectors.groupingBy(v -> v.contentType != null ? v.contentType : "other"));

            Models.Video.Video sampleVideo = seriesEpisodes.isEmpty() ? null : seriesEpisodes.get(0);
            
            // Find the last played video (or first one)
            Models.Video.Video lastPlayedVideo = seriesEpisodes.stream()
                    .filter(v -> v.lastWatched != null)
                    .sorted(Comparator.comparing(v -> ((Models.Video.Video)v).lastWatched).reversed())
                    .findFirst()
                    .orElse(sampleVideo);

            // Build series metadata from first episode (scalar fields only; lazy Hibernate collections need a service method)
            Map<String, Object> seriesInfo = new LinkedHashMap<>();
            // Pre-populate all keys with defaults so template never gets KeyNotFoundException when sampleVideo is null
            seriesInfo.put("overview", "");
            seriesInfo.put("releaseYear", null);
            seriesInfo.put("runtimeMins", null);
            seriesInfo.put("mpaaRating", "");
            seriesInfo.put("imdbRating", null);
            seriesInfo.put("tmdbRating", null);
            seriesInfo.put("metacriticRating", null);
            seriesInfo.put("awards", "");
            if (sampleVideo != null) {
                seriesInfo.put("overview", sampleVideo.overview != null ? sampleVideo.overview : (sampleVideo.description != null ? sampleVideo.description : ""));
                seriesInfo.put("releaseYear", sampleVideo.releaseYear);
                seriesInfo.put("runtimeMins", sampleVideo.runtimeMins);
                seriesInfo.put("mpaaRating", sampleVideo.mpaaRating != null ? sampleVideo.mpaaRating : "");
                seriesInfo.put("imdbRating", sampleVideo.imdbRating);
                seriesInfo.put("tmdbRating", sampleVideo.tmdbRating);
                seriesInfo.put("metacriticRating", sampleVideo.metacriticRating);
                seriesInfo.put("awards", sampleVideo.awards != null ? sampleVideo.awards : "");
            }
            seriesInfo.put("seriesTitle", decodedTitle);
            seriesInfo.put("totalSeasons", seasons.size() + extrasContentTypes.size());

            return seasonListContent
                    .data("seriesTitle", decodedTitle)
                    .data("encodedSeriesTitle", seriesTitle) // Keep original encoded for HTMX sub-requests
                    .data("seasons", seasons)
                    .data("extrasContentTypes", extrasContentTypes)
                    .data("sampleVideo", sampleVideo)
                    .data("lastPlayedVideo", lastPlayedVideo)
                    .data("seriesInfo", seriesInfo)
                    .render();
        } catch (Exception e) {
            LOG.error("Error rendering seasons fragment for show {}: {}", seriesTitle, e.getMessage(), e);
            return "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading seasons</h3><p>" + e.getMessage() + "</p></div>";
        }
    }

    @GET
    @Path("/shows/{seriesTitle}/seasons/{seasonNumber}/episodes-fragment")
    @Blocking
    public String getEpisodesFragment(
            @PathParam("seriesTitle") String seriesTitle,
            @PathParam("seasonNumber") Integer seasonNumber) {
        try {
            String decodedTitle = java.net.URLDecoder.decode(seriesTitle, StandardCharsets.UTF_8);
            LOG.info("Loading episodes for series: {}, season: {}", decodedTitle, seasonNumber);
            
            // Resolve the display season through the metadata layout so a release that
            // splits a season across several folders still lists under one season.
            Services.SeasonLayoutService.Layout layout = null;
            List<Models.Video.Video> episodes = new ArrayList<>();
            if (seasonNumber != null && seasonNumber > 0) {
                layout = seasonLayoutService.resolve(decodedTitle);
                episodes.addAll(layout.episodesFor(seasonNumber));
            }
            if (episodes.isEmpty()) {
                episodes = videoService.findEpisodesForSeason(decodedTitle, seasonNumber);
            }

            // Fallback for case-insensitivity or null season numbers (mapped to season 1)
            if (episodes.isEmpty()) {
                episodes = Models.Video.Video.<Models.Video.Video>listAll().stream()
                    .filter(v -> v.type != null && v.type.equalsIgnoreCase("episode") && 
                            decodedTitle.equalsIgnoreCase(v.seriesTitle) && 
                            (seasonNumber.equals(v.seasonNumber)) &&
                            (v.folder == null || v.folder.isEmpty()) &&
                            (v.contentType == null || "episode".equalsIgnoreCase(v.contentType)))
                    .sorted(Comparator.comparingInt(v -> v.episodeNumber != null ? v.episodeNumber : 0))
                    .collect(Collectors.toList());
            }
            if (layout != null) {
                int[] foldedRange = seasonNumber != null ? layout.absoluteRanges.get(seasonNumber) : null;
                for (Models.Video.Video ep : episodes) {
                    if (layout.metadataFolded && foldedRange != null) {
                        Integer abs = layout.absoluteIndex.get(ep.id);
                        if (abs != null) {
                            ep.displayEpisodeNumber = abs - foldedRange[0] + 1;
                        }
                    } else {
                        ep.displayEpisodeNumber = layout.displayEpisodeNumber.get(ep.id);
                    }
                }
            }

            // Enrich episodes with per-profile progress (batch)
            Map<Long, Models.Video.VideoState> epStates = videoStateService.getOrCreateBatch(episodes);
            for (Models.Video.Video ep : episodes) {
                Models.Video.VideoState vs = epStates.get(ep.id);
                if (vs != null) {
                    ep.watchProgress = vs.watchProgress;
                    ep.watchProgressPercent = vs.watchProgress != null ? (int) Math.round(vs.watchProgress * 100) : 0;
                    ep.watched = vs.watched;
                }
            }

            // Get sub-folders within this season
            List<String> subFolders = videoService.findSubFoldersForSeason(decodedTitle, seasonNumber);
            List<java.util.Map<String, Object>> folderEntries = new ArrayList<>();
            for (String folder : subFolders) {
                long count = videoService.countEpisodesInFolder(decodedTitle, seasonNumber, folder);
                java.util.Map<String, Object> entry = new java.util.HashMap<>();
                entry.put("name", folder);
                entry.put("count", count);
                folderEntries.add(entry);
            }

            List<Models.Video.ExternalVideo> externalEpisodes = externalVideoService.findBySeriesAndSeason(decodedTitle, seasonNumber);

            // TMDb catalogue: episodes that exist in the show but are not in the
            // library (aired = MISSING, future = UNRELEASED, no date = TBA).
            List<Map<String, Object>> missingEpisodes = new ArrayList<>();
            Integer tmdbId = null;
            String seriesToken = null;
            String seriesKind = null;
            try {
                Models.Video.Series series = Models.Video.Series
                        .find("lower(title) = lower(?1)", decodedTitle).firstResult();
                if (series != null) {
                    tmdbId = series.tmdbId;
                    if (series.imdbId != null && !series.imdbId.isBlank()) {
                        seriesToken = series.imdbId;
                        seriesKind = "imdb";
                    } else if (tmdbId != null) {
                        seriesToken = String.valueOf(tmdbId);
                        seriesKind = "tmdb";
                    }
                }
            } catch (RuntimeException e) {
                LOG.debug("Series lookup failed for '{}': {}", decodedTitle, e.getMessage());
            }

            if (tmdbId != null) {
                if (layout != null && layout.metadataFolded && layout.absoluteRanges.containsKey(seasonNumber)) {
                    // TMDb folds the folder seasons into one: match by absolute
                    // position so the trailing episode is not reported against
                    // every folder season.
                    missingEpisodes.addAll(buildFoldedMissingEpisodes(layout, seasonNumber, episodes, tmdbId));
                } else {
                TmdbCatalogService.CatalogSeason catalog =
                        tmdbCatalogService.getSeason(tmdbId, seasonNumber);
                if (catalog != null) {
                    Set<Integer> present = episodes.stream()
                            .map(ep -> ep.displayEpisodeNumber != null ? ep.displayEpisodeNumber
                                    : (ep.episodeNumber != null ? ep.episodeNumber : -1))
                            .collect(Collectors.toSet());
                    for (TmdbCatalogService.CatalogEpisode ep : catalog.episodes()) {
                        if (present.contains(ep.number())) continue;
                        Map<String, Object> item = new HashMap<>();
                        item.put("number", ep.number());
                        item.put("title", ep.name() != null && !ep.name().isBlank()
                                ? ep.name() : "Episode " + ep.number());
                        item.put("overview", ep.overview());
                        item.put("airDate", ep.airDate());
                        item.put("airDateDisplay", formatAirDate(ep.airDate()));
                        item.put("stillUrl", ep.stillPath() != null && ep.stillPath().startsWith("/")
                                ? "https://image.tmdb.org/t/p/w300" + ep.stillPath() : null);
                        boolean future = isFutureDate(ep.airDate());
                        item.put("state", future ? "UNRELEASED"
                                : (ep.airDate() == null || ep.airDate().isBlank() ? "TBA" : "MISSING"));
                        missingEpisodes.add(item);
                    }
                }
                }
            }

            return episodeListContent
                    .data("seriesTitle", decodedTitle)
                    .data("seasonNumber", seasonNumber)
                    .data("episodes", episodes)
                    .data("subFolders", folderEntries)
                    .data("externalEpisodes", externalEpisodes)
                    .data("missingEpisodes", missingEpisodes)
                    .data("seriesToken", seriesToken)
                    .data("seriesKind", seriesKind)
                    .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                    .data("encodedSeriesTitle", seriesTitle)
                    .render();
        } catch (Exception e) {
            LOG.error("Error rendering episodes fragment for show {} season {}: {}", seriesTitle, seasonNumber, e.getMessage(), e);
            return "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading episodes</h3><p>" + e.getMessage() + "</p></div>";
        }
    }

    /**
     * Missing episodes when TMDb folds several folder seasons into one metadata
     * season. Episodes are matched by absolute position in the run and the display
     * number is rebased onto the requested folder season, so a 51-episode metadata
     * season does not mark season 1's episodes 26-51 as missing.
     */
    private List<Map<String, Object>> buildFoldedMissingEpisodes(
            Services.SeasonLayoutService.Layout layout, int displaySeason,
            List<Models.Video.Video> localEpisodes, int tmdbId) {
        List<Map<String, Object>> out = new ArrayList<>();
        int[] range = layout.absoluteRanges.get(displaySeason);
        if (range == null) {
            return out;
        }
        Set<Integer> present = new HashSet<>();
        for (Models.Video.Video ep : localEpisodes) {
            Integer abs = layout.absoluteIndex.get(ep.id);
            if (abs != null) {
                present.add(abs);
            }
        }
        TmdbCatalogService.CatalogShow show = tmdbCatalogService.getShow(tmdbId);
        if (show == null) {
            return out;
        }
        int offset = 0;
        for (Integer season : show.seasons()) {
            if (season == null || season <= 0) {
                continue;
            }
            int count = show.counts().getOrDefault(season, 0);
            if (count <= 0) {
                continue;
            }
            TmdbCatalogService.CatalogSeason catalog = tmdbCatalogService.getSeason(tmdbId, season);
            if (catalog != null) {
                for (TmdbCatalogService.CatalogEpisode ep : catalog.episodes()) {
                    int abs = offset + ep.number();
                    if (abs < range[0] || abs > range[1] || present.contains(abs)) {
                        continue;
                    }
                    int number = abs - range[0] + 1;
                    Map<String, Object> item = new HashMap<>();
                    item.put("number", number);
                    item.put("title", ep.name() != null && !ep.name().isBlank()
                            ? ep.name() : "Episode " + number);
                    item.put("overview", ep.overview());
                    item.put("airDate", ep.airDate());
                    item.put("airDateDisplay", formatAirDate(ep.airDate()));
                    item.put("stillUrl", ep.stillPath() != null && ep.stillPath().startsWith("/")
                            ? "https://image.tmdb.org/t/p/w300" + ep.stillPath() : null);
                    boolean future = isFutureDate(ep.airDate());
                    item.put("state", future ? "UNRELEASED"
                            : (ep.airDate() == null || ep.airDate().isBlank() ? "TBA" : "MISSING"));
                    out.add(item);
                }
            }
            offset += count;
        }
        return out;
    }

    private boolean isFutureDate(String isoDate) {
        if (isoDate == null || isoDate.isBlank()) return false;
        try {
            return java.time.LocalDate.parse(isoDate).isAfter(java.time.LocalDate.now());
        } catch (RuntimeException e) {
            return false;
        }
    }

    /** Day/Month/Year for the "Airs" labels; ISO stays in the JSON for computations. */
    private String formatAirDate(String isoDate) {
        if (isoDate == null || isoDate.isBlank()) return null;
        try {
            return java.time.LocalDate.parse(isoDate)
                    .format(java.time.format.DateTimeFormatter.ofPattern("dd/MM/yyyy"));
        } catch (RuntimeException e) {
            return isoDate;
        }
    }

    @GET
    @Path("/search-external")
    @Blocking
    @Produces(MediaType.APPLICATION_JSON)
    public List<TmdbCatalogService.SearchResult> searchExternal(@QueryParam("q") String q) {
        try {
            return tmdbCatalogService.search(q);
        } catch (RuntimeException e) {
            LOG.warn("External search failed for '{}': {}", q, e.getMessage());
            return List.of();
        }
    }

    @GET
    @Path("/external-details")
    @Blocking
    @Produces(MediaType.APPLICATION_JSON)
    public Response getExternalDetails(@QueryParam("tmdbId") Integer tmdbId,
                                       @QueryParam("type") String type) {
        if (tmdbId == null || tmdbId <= 0) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(Map.of("found", false, "error", "tmdbId is required")).build();
        }
        String hint = type == null ? "" : type.toLowerCase(Locale.ROOT);
        ObjectNode payload;
        try {
            if (hint.contains("movie")) {
                payload = externalMovieCard(tmdbId);
            } else {
                payload = externalShowCard(tmdbId);
                if (payload == null && !hint.contains("tv")) {
                    // No hint at all: the numeric id may also be a movie.
                    payload = externalMovieCard(tmdbId);
                }
            }
        } catch (RuntimeException e) {
            LOG.warn("External details failed for TMDb {} ({}): {}", tmdbId, type, e.getMessage());
            payload = null;
        }
        if (payload == null) {
            return Response.ok(Map.of("found", false, "tmdbId", tmdbId)).build();
        }
        return Response.ok(payload).build();
    }

    /**
     * The same info card as a library show, but sourced entirely from TMDb. Every
     * episode is flagged as missing/unreleased so the SPA never offers playback;
     * per-season snapshots are persisted by {@link TmdbCatalogService}.
     */
    private ObjectNode externalShowCard(Integer tmdbId) {
        TmdbCatalogService.CatalogShow show = tmdbCatalogService.getShow(tmdbId);
        if (show == null || show.title() == null || show.title().isBlank()) {
            return null;
        }
        ObjectNode card = objectMapper.createObjectNode();
        card.put("found", true);
        card.put("inLibrary", false);
        card.put("mediaType", "tv");
        card.put("tmdbId", tmdbId);
        card.put("title", show.title());
        Integer year = yearOf(show.firstAirDate());
        if (year != null) card.put("year", year);
        card.put("overview", show.overview());
        card.put("backdrop", tmdbImageUrl(show.backdropPath(), "w1280"));
        card.put("poster", tmdbImageUrl(show.posterPath(), "w500"));
        card.put("logo", tmdbImageUrl(show.logoPath(), "w500"));
        card.put("voteAverage", round1(show.voteAverage()));
        card.put("status", show.status());
        card.put("nextAirDate", show.nextAirDate());
        card.put("nextAirDateDisplay", formatAirDate(show.nextAirDate()));

        ArrayNode genres = card.putArray("genres");
        for (String genre : show.genres()) genres.add(genre);
        card.put("creator", String.join(", ",
                show.createdBy().isEmpty() ? show.networks() : show.createdBy()));

        List<Integer> seasons = show.seasons();
        ArrayNode seasonArray = card.putArray("seasons");
        for (Integer number : seasons) {
            ObjectNode season = seasonArray.addObject();
            season.put("number", number);
            season.put("episodeCount", show.counts().getOrDefault(number, 0));
        }
        card.put("seasonCount", seasons.size());

        ArrayNode episodes = card.putArray("episodes");
        // Only the first season is loaded up front; other seasons are fetched on
        // demand by /external-season. Each snapshot is cached in
        // SeasonMetadataCache, so later views skip TMDb entirely.
        Integer firstSeason = null;
        for (Integer number : seasons) {
            if (number != null && number > 0) { firstSeason = number; break; }
        }
        if (firstSeason == null && !seasons.isEmpty()) firstSeason = seasons.get(0);
        card.put("episodesSeason", firstSeason == null ? -1 : firstSeason);
        if (firstSeason != null) {
            TmdbCatalogService.CatalogSeason season =
                    tmdbCatalogService.getSeason(tmdbId, firstSeason);
            if (season != null) {
                for (TmdbCatalogService.CatalogEpisode ep : season.episodes()) {
                    episodes.add(catalogEpisodeJson(firstSeason, ep));
                }
            }
        }
        return card;
    }

    /**
     * Episodes for one catalogue season, used by the card's season dropdown for
     * shows that were not preloaded.
     */
    @GET
    @Path("/external-season")
    @Blocking
    @Produces(MediaType.APPLICATION_JSON)
    public Response getExternalSeason(@QueryParam("tmdbId") Integer tmdbId,
                                      @QueryParam("season") Integer season) {
        if (tmdbId == null || tmdbId <= 0 || season == null) {
            return Response.status(Response.Status.BAD_REQUEST)
                    .entity(Map.of("error", "tmdbId and season are required")).build();
        }
        ArrayNode episodes = objectMapper.createArrayNode();
        try {
            TmdbCatalogService.CatalogSeason catalog = tmdbCatalogService.getSeason(tmdbId, season);
            if (catalog != null) {
                for (TmdbCatalogService.CatalogEpisode ep : catalog.episodes()) {
                    episodes.add(catalogEpisodeJson(season, ep));
                }
            }
        } catch (RuntimeException e) {
            LOG.warn("External season failed for TMDb {} S{}: {}", tmdbId, season, e.getMessage());
        }
        return Response.ok(episodes).build();
    }

    private ObjectNode catalogEpisodeJson(int seasonNumber, TmdbCatalogService.CatalogEpisode ep) {
        ObjectNode item = objectMapper.createObjectNode();
        item.put("seasonNumber", seasonNumber);
        item.put("episodeNumber", ep.number());
        item.put("contentType", "episode");
        item.put("episodeTitle", ep.name() != null && !ep.name().isBlank()
                ? ep.name() : "Episode " + ep.number());
        item.put("overview", ep.overview());
        item.put("airDate", ep.airDate());
        item.put("airDateDisplay", formatAirDate(ep.airDate()));
        item.put("stillUrl", tmdbImageUrl(ep.stillPath(), "w300"));
        item.put("missing", true);
        item.put("state", ep.released() ? "MISSING"
                : (ep.airDate() == null || ep.airDate().isBlank() ? "TBA" : "UNRELEASED"));
        return item;
    }

    private ObjectNode externalMovieCard(Integer tmdbId) {
        TmdbCatalogService.CatalogMovie movie = tmdbCatalogService.getMovie(tmdbId);
        if (movie == null || movie.title() == null || movie.title().isBlank()) {
            return null;
        }
        ObjectNode card = objectMapper.createObjectNode();
        card.put("found", true);
        card.put("inLibrary", false);
        card.put("mediaType", "movie");
        card.put("tmdbId", tmdbId);
        card.put("title", movie.title());
        Integer year = yearOf(movie.releaseDate());
        if (year != null) card.put("year", year);
        card.put("overview", movie.overview());
        card.put("backdrop", tmdbImageUrl(movie.backdropPath(), "w1280"));
        card.put("poster", tmdbImageUrl(movie.posterPath(), "w500"));
        card.put("logo", tmdbImageUrl(movie.logoPath(), "w500"));
        card.put("voteAverage", round1(movie.voteAverage()));
        if (movie.runtime() > 0) card.put("runtime", movie.runtime());
        ArrayNode genres = card.putArray("genres");
        for (String genre : movie.genres()) genres.add(genre);
        card.put("creator", movie.director() == null ? "" : movie.director());
        return card;
    }

    /** Only ever expose a TMDb image URL, never an arbitrary path from the payload. */
    private String tmdbImageUrl(String path, String size) {
        if (path == null || !path.startsWith("/")) return null;
        return "https://image.tmdb.org/t/p/" + size + path;
    }

    private Integer yearOf(String isoDate) {
        if (isoDate == null || isoDate.length() < 4) return null;
        try {
            return Integer.parseInt(isoDate.substring(0, 4));
        } catch (NumberFormatException e) {
            return null;
        }
    }

    private double round1(double value) {
        return Math.round(value * 10.0) / 10.0;
    }

    @GET
    @Path("/requests-fragment")
    @Blocking
    public String getRequestsFragment() {
        List<Models.Video.MediaRequest> requests = new ArrayList<>();
        try {
            requests = Models.Video.MediaRequest
                    .find("status = ?1", "PENDING")
                    .page(0, 20).list();
        } catch (RuntimeException e) {
            LOG.warn("Could not load media requests: {}", e.getMessage());
        }
        return requestsFragment.data("requests", requests).render();
    }

    @GET
    @Path("/shows/{seriesTitle}/seasons/{seasonNumber}/folders/{folderName}/episodes-fragment")
    @Blocking
    public String getFolderEpisodesFragment(
            @PathParam("seriesTitle") String seriesTitle,
            @PathParam("seasonNumber") Integer seasonNumber,
            @PathParam("folderName") String folderName) {
        try {
            String decodedTitle = java.net.URLDecoder.decode(seriesTitle, StandardCharsets.UTF_8);
            String decodedFolder = java.net.URLDecoder.decode(folderName, StandardCharsets.UTF_8);
            LOG.info("Loading episodes for series: {}, season: {}, folder: {}", decodedTitle, seasonNumber, decodedFolder);
            
            List<Models.Video.Video> episodes = videoService.findEpisodesForSeasonAndFolder(decodedTitle, seasonNumber, decodedFolder);

            // Enrich episodes with per-profile progress (batch)
            Map<Long, Models.Video.VideoState> folderEpStates = videoStateService.getOrCreateBatch(episodes);
            for (Models.Video.Video ep : episodes) {
                Models.Video.VideoState vs = folderEpStates.get(ep.id);
                if (vs != null) {
                    ep.watchProgress = vs.watchProgress;
                    ep.watchProgressPercent = vs.watchProgress != null ? (int) Math.round(vs.watchProgress * 100) : 0;
                    ep.watched = vs.watched;
                }
            }

            return folderEpisodesContent
                    .data("seriesTitle", decodedTitle)
                    .data("seasonNumber", seasonNumber)
                    .data("folderName", decodedFolder)
                    .data("episodes", episodes)
                    .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                    .data("encodedSeriesTitle", seriesTitle)
                    .render();
        } catch (Exception e) {
            LOG.error("Error rendering folder episodes for {} season {} folder {}: {}", seriesTitle, seasonNumber, folderName, e.getMessage(), e);
            return "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading folder</h3><p>" + e.getMessage() + "</p></div>";
        }
    }

    @GET
    @Path("/shows/{seriesTitle}/extras/{contentType}/episodes-fragment")
    @Blocking
    public String getExtrasEpisodesFragment(
            @PathParam("seriesTitle") String seriesTitle,
            @PathParam("contentType") String contentType) {
        try {
            String decodedTitle = java.net.URLDecoder.decode(seriesTitle, StandardCharsets.UTF_8);
            String decodedContentType = java.net.URLDecoder.decode(contentType, StandardCharsets.UTF_8);
            LOG.info("Loading extras episodes for series: {}, contentType: {}", decodedTitle, decodedContentType);

            List<Models.Video.Video> episodes = videoService.findEpisodesForContentType(decodedTitle, decodedContentType);

            // Enrich with progress (batch)
            Map<Long, Models.Video.VideoState> epStates = videoStateService.getOrCreateBatch(episodes);
            for (Models.Video.Video ep : episodes) {
                Models.Video.VideoState vs = epStates.get(ep.id);
                if (vs != null) {
                    ep.watchProgress = vs.watchProgress;
                    ep.watchProgressPercent = vs.watchProgress != null ? (int) Math.round(vs.watchProgress * 100) : 0;
                    ep.watched = vs.watched;
                }
            }

            // Group episodes by folder for organized display
            Map<String, List<Models.Video.Video>> folderGroups = new LinkedHashMap<>();
            for (Models.Video.Video ep : episodes) {
                String folder = (ep.folder != null && !ep.folder.isEmpty()) ? ep.folder : "Other";
                folderGroups.computeIfAbsent(folder, k -> new ArrayList<>()).add(ep);
            }

            return folderEpisodesContent
                    .data("seriesTitle", decodedTitle)
                    .data("seasonNumber", null)
                    .data("folderName", decodedContentType)
                    .data("episodes", episodes)
                    .data("folderGroups", folderGroups)
                    .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                    .data("encodedSeriesTitle", seriesTitle)
                    .render();
        } catch (Exception e) {
            LOG.error("Error loading extras episodes for {} contentType {}: {}", seriesTitle, contentType, e.getMessage(), e);
            return "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading content</h3></div>";
        }
    }

    @GET
    @Path("/history-fragment")
    @Blocking
    public String getHistoryFragment(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("search") String search) {
        VideoQueryService.PaginatedVideos paginated = videoQueryService.findHistoryPaginated(search, page, limit);
        
        // Enrich history videos with per-profile progress
        for (Models.Video.Video video : paginated.videos) {
            Models.Video.VideoState vs = videoStateService.getOrCreate(video);
            if (vs != null && vs.watchProgress != null && vs.watchProgress > 0) {
                video.watchProgress = vs.watchProgress;
                video.watchProgressPercent = (int) Math.round(vs.watchProgress * 100);
            }
        }
        
        List<Models.Video.ExternalVideo> externalHistoryRaw;
        if (search != null && !search.trim().isEmpty()) {
            String s = search.toLowerCase();
            externalHistoryRaw = Models.Video.ExternalVideo.<Models.Video.ExternalVideo>list("watchProgress > 0 and (LOWER(title) like ?1 or LOWER(seriesTitle) like ?1 or LOWER(episodeTitle) like ?1 or LOWER(description) like ?1)",
                    "%" + s + "%").stream().limit(limit).collect(java.util.stream.Collectors.toList());
        } else {
            externalHistoryRaw = Models.Video.ExternalVideo.list("watchProgress > 0 order by lastUpdated desc");
        }
        List<Map<String, Object>> externalHistory = new java.util.ArrayList<>();
        for (Models.Video.ExternalVideo ev : externalHistoryRaw) {
            Map<String, Object> m = new java.util.HashMap<>();
            m.put("id", ev.id);
            m.put("title", ev.title);
            m.put("seasonNumber", ev.seasonNumber);
            m.put("episodeNumber", ev.episodeNumber);
            m.put("entryType", ev.entryType != null ? ev.entryType.name() : "");
            m.put("watchProgress", ev.watchProgress);
            m.put("progressPercent", ev.watchProgress != null ? (int) Math.round(ev.watchProgress * 100) : 0);
            externalHistory.add(m);
        }
        
        int totalItems = (int) paginated.totalCount + externalHistory.size();
        int totalPages = (int) Math.ceil((double) totalItems / limit);
        boolean hasMore = page < totalPages;
        int nextPage = page + 1;
        
        return videoHistoryFragment
                .data("videos", paginated.videos)
                .data("externalHistory", externalHistory)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("search", search)
                .data("threshold", 0.95)
                .render();
    }
    
    @GET
    @Path("/history-fragment-more")
    @Blocking
    public String getHistoryFragmentMore(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("search") String search) {
        VideoQueryService.PaginatedVideos paginated = videoQueryService.findHistoryPaginated(search, page, limit);
        
        for (Models.Video.Video video : paginated.videos) {
            Models.Video.VideoState vs = videoStateService.getOrCreate(video);
            if (vs != null && vs.watchProgress != null && vs.watchProgress > 0) {
                video.watchProgress = vs.watchProgress;
                video.watchProgressPercent = (int) Math.round(vs.watchProgress * 100);
            }
        }
        
        List<Models.Video.ExternalVideo> externalHistoryRaw;
        if (search != null && !search.trim().isEmpty()) {
            String s = search.toLowerCase();
            externalHistoryRaw = Models.Video.ExternalVideo.<Models.Video.ExternalVideo>list("watchProgress > 0 and (LOWER(title) like ?1 or LOWER(seriesTitle) like ?1 or LOWER(episodeTitle) like ?1 or LOWER(description) like ?1)",
                    "%" + s + "%").stream().limit(limit).collect(java.util.stream.Collectors.toList());
        } else {
            externalHistoryRaw = Models.Video.ExternalVideo.list("watchProgress > 0 order by lastUpdated desc");
        }
        List<Map<String, Object>> externalHistory = new java.util.ArrayList<>();
        for (Models.Video.ExternalVideo ev : externalHistoryRaw) {
            Map<String, Object> m = new java.util.HashMap<>();
            m.put("id", ev.id);
            m.put("title", ev.title);
            m.put("seasonNumber", ev.seasonNumber);
            m.put("episodeNumber", ev.episodeNumber);
            m.put("entryType", ev.entryType != null ? ev.entryType.name() : "");
            m.put("watchProgress", ev.watchProgress);
            m.put("progressPercent", ev.watchProgress != null ? (int) Math.round(ev.watchProgress * 100) : 0);
            externalHistory.add(m);
        }
        
        int totalItems = (int) paginated.totalCount + externalHistory.size();
        int totalPages = (int) Math.ceil((double) totalItems / limit);
        boolean hasMore = page < totalPages;
        int nextPage = page + 1;
        
        return historyItemsFragment
                .data("videos", paginated.videos)
                .data("externalHistory", externalHistory)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("search", search)
                .data("threshold", 0.95)
                .render();
    }

    @GET
    @Path("/admin-history-fragment")
    @Blocking
    public String getAdminHistoryFragment(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("search") String search,
            @Context HttpHeaders headers) {
        if (!authService.isAdmin(headers)) {
            throw new WebApplicationException(Response.status(Response.Status.FORBIDDEN).build());
        }
        VideoQueryService.PaginatedHistoryEntries paginated = videoQueryService.findAllHistoryPaginated(search, page, limit);
        
        boolean hasMore = page * limit < paginated.totalCount;
        int nextPage = page + 1;
        
        return adminVideoHistoryFragment
                .data("history", paginated.entries)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("search", search)
                .data("getProfileInitials", (java.util.function.Function<Long, String>) this::getProfileInitials)
                .data("formatDateTime", (java.util.function.Function<java.time.LocalDateTime, String>) dt -> dt == null ? "" : dt.format(java.time.format.DateTimeFormatter.ofPattern("MMM d, yyyy h:mm a")))
                .data("formatDateTimeISO", (java.util.function.Function<java.time.LocalDateTime, String>) dt -> dt == null ? "" : dt.atOffset(java.time.ZoneOffset.UTC).format(java.time.format.DateTimeFormatter.ISO_OFFSET_DATE_TIME))
                .render();
    }
    
    @GET
    @Path("/admin-history-fragment-more")
    @Blocking
    public String getAdminHistoryFragmentMore(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("search") String search,
            @Context HttpHeaders headers) {
        if (!authService.isAdmin(headers)) {
            throw new WebApplicationException(Response.status(Response.Status.FORBIDDEN).build());
        }
        VideoQueryService.PaginatedHistoryEntries paginated = videoQueryService.findAllHistoryPaginated(search, page, limit);
        
        boolean hasMore = page * limit < paginated.totalCount;
        int nextPage = page + 1;
        
        return adminHistoryItemsFragment
                .data("history", paginated.entries)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("search", search)
                .data("getProfileInitials", (java.util.function.Function<Long, String>) this::getProfileInitials)
                .data("formatDateTime", (java.util.function.Function<java.time.LocalDateTime, String>) dt -> dt == null ? "" : dt.format(java.time.format.DateTimeFormatter.ofPattern("MMM d, yyyy h:mm a")))
                .data("formatDateTimeISO", (java.util.function.Function<java.time.LocalDateTime, String>) dt -> dt == null ? "" : dt.atOffset(java.time.ZoneOffset.UTC).format(java.time.format.DateTimeFormatter.ISO_OFFSET_DATE_TIME))
                .render();
    }

    @GET
    @Path("/suggestion-fragment")
    @Blocking
    public String getSuggestionFragment() {
        return suggestionFragment.render();
    }

    @POST
    @Path("/suggestion")
    @Consumes(MediaType.APPLICATION_FORM_URLENCODED)
    @Produces(MediaType.APPLICATION_JSON)
    public Response submitSuggestion(@FormParam("content") String content) {
        if (content == null || content.trim().isEmpty()) {
            return Response.ok(ApiResponse.error("Content is required")).build();
        }
        videoSuggestionService.addSuggestion(content);
        return Response.ok(ApiResponse.success("Suggestion submitted")).build();
    }

    @GET
    @Path("/admin-suggestions-fragment")
    @Blocking
    public String getAdminSuggestionsFragment() {
        List<Models.Video.VideoSuggestion> suggestions = videoSuggestionService.findAll();
        return adminSuggestionsFragment
                .data("suggestions", suggestions)
                .data("getProfileInitials", (java.util.function.Function<Long, String>) this::getProfileInitials)
                .data("formatDateTime", (java.util.function.Function<java.time.LocalDateTime, String>) dt -> dt == null ? "" : dt.format(java.time.format.DateTimeFormatter.ofPattern("MMM d, yyyy h:mm a")))
                .render();
    }

    @DELETE
    @Path("/suggestion/{id}")
    @Produces(MediaType.APPLICATION_JSON)
    public Response deleteSuggestion(@PathParam("id") Long id) {
        videoSuggestionService.delete(id);
        return Response.ok(ApiResponse.success("Suggestion deleted")).build();
    }

    @GET
    @Path("/watchlist-fragment")
    @Blocking
    public String getWatchlistFragment(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("search") String search) {
        VideoQueryService.PaginatedVideos paginated = videoQueryService.findWatchlistPaginated(search, page, limit);
        
        long totalItems = paginated.totalCount;
        int totalPages = (int) Math.ceil((double) totalItems / limit);
        boolean hasMore = page < totalPages;
        int nextPage = page + 1;
        
        return videoWatchlistFragment
                .data("videos", paginated.videos)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("search", search)
                .render();
    }
    
    @GET
    @Path("/watchlist-fragment-more")
    @Blocking
    public String getWatchlistFragmentMore(
            @QueryParam("page") @DefaultValue("1") int page,
            @QueryParam("limit") @DefaultValue("40") int limit,
            @QueryParam("search") String search) {
        VideoQueryService.PaginatedVideos paginated = videoQueryService.findWatchlistPaginated(search, page, limit);
        
        long totalItems = paginated.totalCount;
        int totalPages = (int) Math.ceil((double) totalItems / limit);
        boolean hasMore = page < totalPages;
        int nextPage = page + 1;
        
        return watchlistItemsFragment
                .data("videos", paginated.videos)
                .data("limit", limit)
                .data("nextPage", nextPage)
                .data("hasMore", hasMore)
                .data("search", search)
                .render();
    }

    @GET
    @Path("/live-tv-fragment")
    @Blocking
    public String getLiveTvFragment() {
        return liveChannelFragment.render();
    }

    @GET
    @Path("/details-fragment/{videoId}")
    @Blocking
    public String getDetailsFragment(@PathParam("videoId") Long videoId) {
        Models.Video.Video item = videoService.find(videoId);
        if (item == null) return "<div class='notification is-danger'>Video not found</div>";
        
        return detailsFragment
                .data("item", item)
                .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                .data("json", (ValueResolver) (ctx) -> {
                    try { return java.util.concurrent.CompletableFuture.completedFuture(objectMapper.writeValueAsString(ctx.getBase())); }
                    catch (Exception e) { return java.util.concurrent.CompletableFuture.completedFuture("{}"); }
                }).render();
    }

    @GET
    @Path("/playback-fragment")
    @Blocking
    public String getPlaybackFragment(
            @QueryParam("videoId") Long videoId,
            @QueryParam("collectionId") Long collectionId,
            @QueryParam("cinema") Boolean cinema,
            @QueryParam("profileId") Long profileId,
            @HeaderParam("User-Agent") String userAgent,
            @Context HttpHeaders headers) {
        // This endpoint now reads the resume position for profileId, so the profile
        // has to belong to the caller. reportProgress guards the same parameter;
        // without this, another account's profile id returned their position.
        // A missing id keeps the legacy "active profile" behaviour.
        if (profileId != null) {
            var user = authService.getCurrentUser(headers);
            if (user == null) {
                throw new WebApplicationException(Response.status(Response.Status.UNAUTHORIZED).build());
            }
            Profile profile = Profile.findById(profileId);
            if (profile == null || profile.userId == null || !profile.userId.equals(user.id)) {
                LOG.warn("Rejected playback fragment for profile {} requested by user {}", profileId, user.id);
                throw new WebApplicationException(Response.status(Response.Status.FORBIDDEN).build());
            }
        }
        VideoService.PlaybackData data = videoService.getPlaybackData(videoId, collectionId, userAgent, profileId);
        if (data == null) return "<div class='notification is-warning'>No video available for playback</div>";

        Models.Video.Video item = data.item;

        // On-demand IntroDB enrichment: async, fire-and-forget, never blocks the fragment response
        if (item != null && "episode".equalsIgnoreCase(item.type) && item.introStart == null) {
            Long vid = videoId; // capture, never pass the managed entity across threads
            if (enrichmentTriggered.add(vid)) {
                executor.submit(() -> {
                    io.quarkus.arc.ManagedContext requestContext = io.quarkus.arc.Arc.container().requestContext();
                    if (!requestContext.isActive()) requestContext.activate();
                    try {
                        Models.Video.Video v = videoService.findById(vid);
                        if (v != null && "episode".equalsIgnoreCase(v.type) && v.introStart == null) {
                            videoMetadataService.enrichVideoWithIntroData(v);
                        }
                    } catch (Exception e) {
                        LOG.warn("On-demand IntroDB enrichment failed for video {}: {}", vid, e.getMessage());
                    } finally {
                        if (requestContext.isActive()) requestContext.deactivate();
                    }
                });
            }
        }

        Template tmpl = Boolean.TRUE.equals(cinema) ? playbackFragmentCinema : playbackFragment;
        return tmpl
                .data("item", data.item)
                .data("resumeTime", data.resumeTime)
                .data("needsTranscoding", data.needsTranscoding)
                .data("needsConversion", data.needsConversion)
                .data("conversionJobId", data.conversionJobId)
                .data("conversionStatus", data.conversionStatus)
                .data("nextEpisodeId", data.nextEpisodeId)
                .data("prevEpisodeId", data.prevEpisodeId)
                .data("autoSkipIntro", data.autoSkipIntro)
                .data("autoSkipRecap", data.autoSkipRecap)
                .data("autoSkipOutro", data.autoSkipOutro)
                .data("defaultPlayer", data.defaultPlayer)
                .data("hlsStreaming", data.hlsStreaming)
                .data("carouselItems", data.carouselItems)
                .data("currentCarouselIndex", data.currentCarouselIndex)
                .data("carouselTitle", data.carouselTitle)
                .data("hasCarousel", data.hasCarousel)
                .data("collectionId", data.collectionId)
                .data("collectionName", data.collectionName != null ? data.collectionName : "")
                .data("infoSection", data.infoSection)
                .data("formatDuration", (Function<Integer, String>) this::formatDuration)
                .data("json", (ValueResolver) (ctx) -> {
                    try { return java.util.concurrent.CompletableFuture.completedFuture(objectMapper.writeValueAsString(ctx.getBase())); }
                    catch (Exception e) { return java.util.concurrent.CompletableFuture.completedFuture("{}"); }
                }).render();
    }

    @GET
    @Path("/subtitle-selector-fragment")
    @Blocking
    public String getSubtitleSelectorFragment() { return subtitleTrackSelector.render(); }

    @GET
    @Path("/subtitle-settings-fragment")
    @Blocking
    public String getSubtitleSettingsFragment() { return subtitleSettingsComponent.render(); }

    // ==================== HELPERS ====================

    private String createSimpleCardHTML(Models.Video.Video item) {
        String title = item.title != null ? item.title : (item.seriesTitle != null ? item.seriesTitle : "Unknown");
        boolean isEpisode = item.type != null && "episode".equalsIgnoreCase(item.type);
        String dataAttrs = isEpisode && item.seriesTitle != null
            ? "data-video-id='" + item.id + "' data-series-title='" + escapeHtml(item.seriesTitle) + "' data-type='Episode'"
            : "data-video-id='" + item.id + "' data-type='" + (item.type != null ? item.type : "Video") + "'";

        // Build meta - episode number or release year
        String meta = "";
        if (isEpisode) {
            meta = "S" + (item.seasonNumber != null ? item.seasonNumber : "?") + "E" + (item.episodeNumber != null ? item.episodeNumber : "?");
        } else if (item.releaseYear != null) {
            meta = String.valueOf(item.releaseYear).replace("%", "%%");
        }

        // Progress bar HTML - get per-profile watch progress
        String progressBar = "";
        Models.Video.VideoState progress = videoStateService.getOrCreate(item);
        if (progress != null && progress.watchProgress != null && progress.watchProgress > 0) {
            int progressPercent = (int)(progress.watchProgress * 100);
            progressBar = "<div class='card-progress-container'><div class='card-progress-bar' style='width: " + progressPercent + "%%'></div></div>";
        }

        String vThumb = "/api/video/thumbnail/" + item.id;
        String vSrcset = srcsetFor(vThumb);
        return String.format(
            "<div class='streaming-card' %s onclick=\"window.selectItem(%d, 'details')\">" +
            "<div class='card-image-container'><img class='card-image' src='%s' srcset='%s' sizes='(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px' loading='lazy'>" +
            "<div class='card-play-overlay'><div class='card-play-btn' onclick=\"event.stopPropagation(); window.selectItem(%d, 'play')\"><i class='pi pi-play'></i></div></div>" +
            progressBar +
            "</div><div class='card-content'><div class='card-title'>%s</div><div class='card-meta'>%s</div></div></div>",
            dataAttrs, item.id, vThumb, vSrcset, item.id, escapeHtml(title), meta
        );
    }

    /** Responsive artwork candidates for the card endpoints (all support ?w=). */
    private static String srcsetFor(String url) {
        return url + "?w=144 144w, " + url + "?w=288 288w, " + url + "?w=400 400w";
    }

    private String createExternalCardHTML(Models.Video.ExternalVideo ev) {
        String title = ev.title != null ? escapeHtml(ev.title) : "External";
        boolean isEpisode = ev.entryType == Models.ExistingVideo.EPISODE;
        String meta = isEpisode
            ? "S" + (ev.seasonNumber != null ? ev.seasonNumber : "?") + "E" + (ev.episodeNumber != null ? ev.episodeNumber : "?")
            : "External";
        // Try to use the series thumbnail for external episodes
        Long thumbnailId = null;
        if (isEpisode && ev.seriesTitle != null && !ev.seriesTitle.isBlank()) {
            Models.Video.Video sample = Models.Video.Video.find("type = ?1 and seriesTitle = ?2 and isActive = ?3",
                    "episode", ev.seriesTitle, true).firstResult();
            if (sample != null) thumbnailId = sample.id;
        }
        if (thumbnailId != null) {
            return "<div class='streaming-card' onclick=\"playExternalEntry(" + ev.id + ")\">" +
                   "<div class='card-image-container'>" +
                   "<img class='card-image' src='/api/video/thumbnail/" + thumbnailId + "' srcset='" + srcsetFor("/api/video/thumbnail/" + thumbnailId) + "' sizes='(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px' loading='lazy'>" +
                   "<div class='card-play-overlay'><div class='card-play-btn' onclick=\"event.stopPropagation(); playExternalEntry(" + ev.id + ")\"><i class='pi pi-play'></i></div></div>" +
                   "<div style='position:absolute;top:8px;right:8px;z-index:2;'><span class='tag is-warning is-light is-small' style='font-size:0.6rem;'>Ext</span></div>" +
                   "</div>" +
                   "<div class='card-content'><div class='card-title'>" + title + "</div><div class='card-meta'>" + escapeHtml(meta) + "</div></div></div>";
        }
        // Fallback: stylized placeholder
        String icon = isEpisode ? "pi pi-desktop" : "pi pi-video";
        return "<div class='streaming-card' onclick=\"playExternalEntry(" + ev.id + ")\">" +
               "<div class='card-image-container'>" +
               "<div class='carousel-empty-state' style='height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;background:rgba(255,255,255,0.03);'>" +
               "<i class='" + icon + "' style='font-size:2rem;opacity:0.4;color:" + (isEpisode ? "#00d2d3" : "#5f27cd") + ";'></i>" +
               "<span class='tag is-small is-light mt-2' style='font-size:0.6rem;opacity:0.6;'>" + (isEpisode ? "Series" : "External") + "</span>" +
               "</div>" +
               "</div>" +
               "<div class='card-content'><div class='card-title'>" + title + "</div><div class='card-meta'>" + escapeHtml(meta) + "</div></div></div>";
    }

    private String createSimpleCarouselHTML(String title, List<Models.Video.Video> items, String iconClass, String iconColor, String badge, String carouselId) {
        if (items == null || items.isEmpty()) return "";
        StringBuilder html = new StringBuilder("<div class='streaming-carousel-section'>");
        
        // Header with title and controls
        html.append("<div class='carousel-header'>");
        html.append("<div class='carousel-title-section'>");
        html.append("<i class='").append(iconClass).append("' style='color: ").append(iconColor).append("'></i>");
        html.append("<h2 class='carousel-title'>").append(escapeHtml(title)).append("</h2>");
        if (badge != null && !badge.isEmpty()) {
            html.append("<span class='carousel-badge'>").append(badge).append("</span>");
        }
        html.append("</div>");
        
        // Carousel controls moved to header
        html.append("<div class='carousel-controls'>");
        html.append("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('").append(carouselId).append("', 'left')\"><i class='pi pi-chevron-left'></i></button>");
        html.append("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('").append(carouselId).append("', 'right')\"><i class='pi pi-chevron-right'></i></button>");
        html.append("</div>");
        html.append("</div>"); // End carousel-header

        // Container for items
        html.append("<div class='carousel-container'>");
        html.append("<div class='streaming-carousel' id='").append(carouselId).append("'>");
        for (Models.Video.Video item : items) html.append(createSimpleCardHTML(item));
        html.append("</div></div></div>");
        return html.toString();
    }

    private String createCollectionCarouselHTML(List<CollectionWatchProgress> items) {
        StringBuilder html = new StringBuilder("<div class='streaming-carousel-section'>");
        html.append("<div class='carousel-header'>");
        html.append("<div class='carousel-title-section'>");
        html.append("<i class='pi pi-th-large' style='color: #00b894'></i>");
        html.append("<h2 class='carousel-title'>Continue Watching Collections</h2>");
        html.append("<span class='carousel-badge'>COLLECTIONS</span>");
        html.append("</div>");
        html.append("<div class='carousel-controls'>");
        html.append("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('collection-progress-carousel', 'left')\"><i class='pi pi-chevron-left'></i></button>");
        html.append("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('collection-progress-carousel', 'right')\"><i class='pi pi-chevron-right'></i></button>");
        html.append("</div>");
        html.append("</div>");
        html.append("<div class='carousel-container'>");
        html.append("<div class='streaming-carousel' id='collection-progress-carousel'>");
        for (CollectionWatchProgress p : items) {
            if (p.collection == null) continue;
            String name = escapeHtml(p.collection.name != null ? p.collection.name : "Collection");
            int pct = (int) Math.round(p.progress * 100);
            Long thumbnailId = null;
            if (p.lastVideoId != null) thumbnailId = p.lastVideoId;
            if (thumbnailId == null && p.collection.coverVideoId != null) thumbnailId = p.collection.coverVideoId;
            if (thumbnailId == null) {
                Models.Video.CollectionEntry sample = Models.Video.CollectionEntry.find("collection = ?1 order by orderIndex", p.collection).firstResult();
                if (sample != null && sample.video != null) thumbnailId = sample.video.id;
            }
            String imgTag = thumbnailId != null
                ? "<img class='card-image' src='/api/video/thumbnail/" + thumbnailId + "' srcset='" + srcsetFor("/api/video/thumbnail/" + thumbnailId) + "' sizes='(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px' loading='lazy'>"
                : "<div class='carousel-empty-state' style='height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;background:rgba(255,255,255,0.04);'><i class='pi pi-th-large' style='font-size:2rem;opacity:0.3;color:#00b894;'></i></div>";
            html.append("<div class='streaming-card' onclick=\"window.playCollection(")
                .append(p.collection.id).append(", ").append(p.lastEntryIndex).append(")\">")
                .append("<div class='card-image-container'>").append(imgTag)
                .append("<div class='card-play-overlay'><div class='card-play-btn' onclick=\"event.stopPropagation(); window.playCollection(")
                .append(p.collection.id).append(", ").append(p.lastEntryIndex).append(")\"><i class='pi pi-play'></i></div></div>")
                .append("<div class='continue-progress'><div class='progress-bar' style='width:").append(pct).append("%;'></div></div>")
                .append("</div>")
                .append("<div class='card-content'><div class='card-title'>").append(name).append("</div>")
                .append("<div class='card-meta'>").append(p.completedEntries).append("/").append(p.totalEntries).append(" watched</div></div>")
                .append("</div>");
        }
        html.append("</div></div></div>");
        return html.toString();
    }

    private Map<String, Object> getCarouselData() {
        List<Models.Video.Video> movies = Models.Video.Video.find("isActive = ?1 and type = ?2 order by dateAdded desc", true, "movie")
            .range(0, 99).list();
        List<Models.Video.Video> episodes = Models.Video.Video.find("isActive = ?1 and type = ?2 and seriesTitle is not null and (contentType is null or contentType = 'episode') order by dateAdded desc", true, "episode")
            .list();
        Map<String, Object> data = new HashMap<>();
        
        // Continue Watching - based on per-profile VideoState progress
        java.util.Set<String> seenContinue = new java.util.HashSet<>();
        List<Models.Video.Video> continueWatching = new java.util.ArrayList<>();
        
        List<Models.Video.VideoState> inProgress = videoStateService.getInProgressVideos();
        for (Models.Video.VideoState vs : inProgress) {
            if (vs.video != null && vs.video.isActive) {
                String key = getDedupeKey(vs.video);
                if (seenContinue.add(key)) {
                    continueWatching.add(vs.video);
                    // Attach per-profile progress to video for UI display
                    vs.video.watchProgress = vs.watchProgress;
                }
                if (continueWatching.size() >= 10) break;
            }
        }
        data.put("continueWatching", continueWatching);
        
        // New releases - dedupe by show/movie to avoid multiple episodes of same show
        List<Models.Video.Video> allNewReleases = new ArrayList<>();
        allNewReleases.addAll(movies);
        allNewReleases.addAll(episodes);
        java.util.Set<String> seenNewReleases = new java.util.HashSet<>();
        data.put("newReleases", allNewReleases.stream()
            .sorted((v1, v2) -> (v2.dateAdded != null ? v2.dateAdded : java.time.LocalDateTime.MIN).compareTo(v1.dateAdded != null ? v1.dateAdded : java.time.LocalDateTime.MIN))
            .filter(v -> {
                String key = getDedupeKey(v);
                return seenNewReleases.add(key);
            })
            .limit(20).collect(Collectors.toList()));
        
        data.put("movies", movies.stream().limit(20).collect(Collectors.toList()));
        
        // TV Shows - dedupe by series title
        java.util.Set<String> seenShows = new java.util.HashSet<>();
        data.put("tvShows", episodes.stream()
            .filter(v -> v.type != null && "episode".equalsIgnoreCase(v.type) && v.seriesTitle != null)
            .filter(v -> {
                String normalized = v.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
                return seenShows.add(normalized);
            })
            .limit(20).collect(Collectors.toList()));
        
        // Trending - dedupe by show/movie
        List<Models.Video.Video> allTrending = new ArrayList<>();
        allTrending.addAll(movies);
        allTrending.addAll(episodes);
        java.util.Set<String> seenTrending = new java.util.HashSet<>();
        data.put("trending", allTrending.stream()
            .skip(Math.min(10, allTrending.size()))
            .filter(v -> {
                String key = getDedupeKey(v);
                return seenTrending.add(key);
            })
            .limit(15).collect(Collectors.toList()));
        return data;
    }
    
    private String getDedupeKey(Models.Video.Video v) {
        if (v.type != null && "episode".equalsIgnoreCase(v.type) && v.seriesTitle != null) {
            return "show:" + v.seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "");
        }
        return "video:" + v.id;
    }

    private String formatDuration(Integer s) { return s == null ? "0:00" : String.format("%d:%02d", s / 60, s % 60); }
    private String toJson(Object o) { try { return objectMapper.writeValueAsString(o); } catch (Exception e) { return "{}"; } }
    private String escapeHtml(String t) { return t == null ? "" : t.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace("\"", "&quot;").replace("'", "&#39;"); }
    
    private List<Integer> getPaginationNumbers(int c, int t) {
        List<Integer> res = new ArrayList<>();
        if (t <= 0) return res;
        for (int i = 1; i <= t; i++) if (i == 1 || i == t || Math.abs(i - c) <= 2) res.add(i);
        return res;
    }

    // Helper records for passing series and season info to templates
    public record SeriesTitleEntry(String rawTitle, String encodedTitle, String cssId, Long sampleVideoId) {}
    public record SeasonEntry(Integer seasonNumber, Long sampleVideoId, String seasonName, String seasonSuffix,
                              int watched, int total, int expected) {
        public int getPercent() { return total > 0 ? watched * 100 / total : 0; }
        public int getAvailabilityPercent() { return expected > 0 ? total * 100 / expected : 0; }
    }
    public static class SeasonProgress {
        public int watched;
        public int total;
        public int percent;
        public SeasonProgress(int watched, int total) {
            this.watched = watched;
            this.total = total;
            this.percent = total > 0 ? watched * 100 / total : 0;
        }
    }
    public static class SeriesProgress {
        public int watched;
        public int total;
        public int percent;
        public SeriesProgress(int watched, int total) {
            this.watched = watched;
            this.total = total;
            this.percent = total > 0 ? watched * 100 / total : 0;
        }
    }
    
    private String getProfileInitials(Long profileId) {
        if (profileId == null) return "?";
        Profile profile = Profile.findById(profileId);
        String name = profile != null ? profile.name : null;
        if (name == null || name.isEmpty()) return "?";
        String[] parts = name.trim().split("\\s+");
        if (parts.length == 1) return parts[0].substring(0, Math.min(2, parts[0].length())).toUpperCase();
        return (parts[0].charAt(0) + "" + parts[parts.length - 1].charAt(0)).toUpperCase();
    }
    // ==================== LIVE CHANNEL PLAYBACK ====================

    @GET
    @Path("/live-channel-playback-fragment")
    @Blocking
    public String getLiveChannelPlaybackFragment(@QueryParam("channelId") Long channelId) {
        if (channelId == null) {
            return "<div class='notification is-warning'>No channel specified</div>";
        }

        Models.Video.LiveChannel channel = Models.Video.LiveChannel.findById(channelId);
        if (channel == null) {
            return "<div class='notification is-warning'>Channel not found</div>";
        }

        String streamUrl = channel.streamUrl;
        if (streamUrl == null || streamUrl.isBlank()) {
            return "<div class='notification is-danger'>Channel has no stream URL</div>";
        }
        String proxyUrl = "/api/video/external/proxy/stream?url=" + java.net.URLEncoder.encode(streamUrl, java.nio.charset.StandardCharsets.UTF_8)
                + "&channelId=" + channel.id
                + "&title=" + java.net.URLEncoder.encode(
                        channel.name != null ? channel.name : "Live Channel", java.nio.charset.StandardCharsets.UTF_8);

        String defaultPlayer = "simple";
        try {
            Models.Settings.Settings settings = settingsService.getOrCreateSettings();
            if (settings.getDefaultPlayer() != null && !settings.getDefaultPlayer().isBlank()) {
                defaultPlayer = settings.getDefaultPlayer();
            }
        } catch (Exception e) {
            LOG.warn("Failed to resolve default player, using simple: " + e.getMessage());
        }

        return liveChannelPlayerFragment
                .data("channelId", channel.id)
                .data("channelName", channel.name != null ? channel.name : "Live Channel")
                .data("streamUrl", proxyUrl)
                .data("logoUrl", channel.logoUrl != null ? channel.logoUrl : "")
                .data("groupTitle", channel.groupTitle != null ? channel.groupTitle : "")
                .data("groupTitles", String.join(";", channel.allGroupTitles()))
                .data("country", channel.country != null ? channel.country : "")
                .data("defaultPlayer", defaultPlayer)
                .render();
    }

    @GET
    @Path("/now-playing-fragment")
    @Blocking
    public String nowPlayingFragment() {
        return nowPlayingTemplate.render();
    }

    @GET
    @Path("/now-playing-carousel")
    @Blocking
    public String nowPlayingCarousel(@QueryParam("videoId") Long videoId) {
        Models.Video.Video item = videoService.find(videoId);
        if (item == null) return "";
        List<Map<String, Object>> carouselItems = new ArrayList<>();
        String carouselTitle = "";
        String videoType = item.type != null ? item.type.toLowerCase() : "";
        if (videoType.contains("episode") && item.seriesTitle != null && !item.seriesTitle.isBlank()) {
            carouselTitle = "Episodes — " + item.seriesTitle;
            List<Video> episodes = videoService.findEpisodesForSeries(item.seriesTitle);
            int idx = 0;
            for (Video ep : episodes) {
                Map<String, Object> ci = new LinkedHashMap<>();
                ci.put("id", ep.id);
                ci.put("title", ep.title != null ? ep.title : "");
                ci.put("seriesTitle", ep.seriesTitle != null ? ep.seriesTitle : "");
                ci.put("seasonNumber", ep.seasonNumber != null ? ep.seasonNumber : 0);
                ci.put("episodeNumber", ep.episodeNumber != null ? ep.episodeNumber : 0);
                ci.put("type", ep.type != null ? ep.type : "");
                ci.put("mediaType", "video");
                ci.put("thumbnailPath", ep.thumbnailPath);
                boolean isCurrent = ep.id.equals(videoId);
                ci.put("isCurrent", isCurrent);
                ci.put("entryId", null);
                ci.put("collectionId", null);
                carouselItems.add(ci);
                idx++;
            }
        }
        boolean hasCarousel = !carouselItems.isEmpty();
        return nowPlayingCarouselTemplate
                .data("carouselItems", carouselItems)
                .data("carouselTitle", carouselTitle)
                .data("hasCarousel", hasCarousel)
                .render();
    }

    @GET
    @Path("/series/{seriesTitle}/episodes")
    @Blocking
    @Produces(MediaType.APPLICATION_JSON)
    public String getSeriesEpisodesJSON(@PathParam("seriesTitle") String seriesTitle) {
        try {
            String decodedTitle = java.net.URLDecoder.decode(seriesTitle, StandardCharsets.UTF_8);
            List<Models.Video.Video> episodes = videoService.findEpisodesForSeries(decodedTitle);

            // Fallback for case-insensitivity
            if (episodes.isEmpty()) {
                episodes = Models.Video.Video.<Models.Video.Video>listAll().stream()
                    .filter(v -> v.type != null && v.type.equalsIgnoreCase("episode")
                            && (v.contentType == null || "episode".equalsIgnoreCase(v.contentType))
                            && decodedTitle.equalsIgnoreCase(v.seriesTitle))
                    .sorted(Comparator.comparingInt(v -> v.episodeNumber != null ? v.episodeNumber : 0))
                    .collect(java.util.stream.Collectors.toList());
            }

            // Enrich with progress (batch)
            Map<Long, Models.Video.VideoState> epStates = videoStateService.getOrCreateBatch(episodes);
            for (Models.Video.Video ep : episodes) {
                Models.Video.VideoState vs = epStates.get(ep.id);
                if (vs != null) {
                    ep.watchProgress = vs.watchProgress;
                    ep.watchProgressPercent = vs.watchProgress != null ? (int) Math.round(vs.watchProgress * 100) : 0;
                    ep.watched = vs.watched;
                }
            }

            // Resolve the shared series synopsis once through the service layer
            // (transactional) so episode cards can fall back to it without
            // per-episode lazy loads outside a session.
            String seriesSynopsis = videoService.getSeriesSynopsis(decodedTitle);

            // Build lightweight list — include series.id so JS can fetch full Series entity
            List<Map<String, Object>> result = new ArrayList<>();
            for (Models.Video.Video v : episodes) {
                Map<String, Object> item = new LinkedHashMap<>();
                item.put("id", v.id);
                item.put("title", v.title);
                item.put("episodeTitle", v.episodeTitle);
                // Include series.id (just the ID, not the full entity) so JS can fetch /api/series/{id}
                if (v.series != null) {
                    item.put("series", java.util.Map.of("id", v.series.id));
                }
                item.put("seriesTitle", v.seriesTitle);
                item.put("type", v.type);
                item.put("seasonNumber", v.seasonNumber);
                item.put("episodeNumber", v.episodeNumber);
                item.put("seasonName", v.seasonName);
                item.put("seasonSuffix", v.seasonSuffix);
                item.put("contentType", v.contentType);
                // Container extension only (not the full path) so the client can
                // render the native-playback badge without exposing file paths
                // in this lightweight episode list.
                String container = null;
                if (v.path != null) {
                    int dot = v.path.lastIndexOf('.');
                    if (dot >= 0 && dot < v.path.length() - 1) {
                        container = v.path.substring(dot + 1).toLowerCase(java.util.Locale.ROOT);
                    }
                }
                item.put("container", container);
                item.put("releaseYear", v.releaseYear);
                // Episode cards prefer the episode's own description; fall back to
                // the series synopsis when the episode has none.
                String description = v.description != null ? v.description : (v.overview != null ? v.overview : "");
                if (description.isBlank()) {
                    description = seriesSynopsis;
                }
                item.put("description", description);
                item.put("overview", v.overview);
                item.put("imdbRating", v.imdbRating);
                item.put("tmdbRating", v.tmdbRating);
                item.put("duration", v.duration);
                item.put("runtimeMins", v.runtimeMins);
                item.put("dateAdded", v.dateAdded != null ? v.dateAdded.toString() : null);
                Models.Video.VideoState favoriteState = epStates.get(v.id);
                item.put("favorite", favoriteState != null
                        && Boolean.TRUE.equals(favoriteState.favorite));
                item.put("thumbnailPath", v.thumbnailPath);
                item.put("backdropPath", v.backdropPath);
                item.put("posterPath", v.posterPath);
                item.put("watchProgress", v.watchProgress);
                item.put("watchProgressPercent", v.watchProgressPercent);
                item.put("watched", v.watched);
                result.add(item);
            }

            // TMDb catalogue: append episodes that are not in the library so the
            // info modal can render them (Missing / Unreleased / TBA).
            try {
                Models.Video.Series series = Models.Video.Series
                        .find("lower(title) = lower(?1)", decodedTitle).firstResult();
                if (series != null && series.tmdbId != null) {
                    boolean hasImdb = series.imdbId != null && !series.imdbId.isBlank();
                    String requestToken = hasImdb ? series.imdbId : String.valueOf(series.tmdbId);
                    String requestKind = hasImdb ? "imdb" : "tmdb";
                    Set<Long> present = episodes.stream()
                            .filter(e -> e.seasonNumber != null && e.episodeNumber != null)
                            .map(e -> (long) e.seasonNumber * 1000 + e.episodeNumber)
                            .collect(Collectors.toSet());

                    TmdbCatalogService.CatalogShow show = tmdbCatalogService.getShow(series.tmdbId);
                    List<Integer> seasonNumbers = show != null ? show.seasons() : List.of();

                    // The same run can be stored under different season boundaries
                    // than TMDb's (e.g. 58/78/12 locally vs 62/74/12 on TMDb). Slot
                    // matching would then flag episodes as "missing" even though
                    // they exist under another local season. When the library holds
                    // exactly as many episodes as TMDb lists, compare by absolute
                    // episode number instead of by (season, episode) slot.
                    Map<Integer, Integer> localLengths = inferLocalSeasonLengths(episodes);
                    Set<Integer> localAbsolute = new HashSet<>();
                    for (Video local : episodes) {
                        if (local.seasonNumber == null || local.seasonNumber <= 0
                                || local.episodeNumber == null || local.episodeNumber <= 0) {
                            continue;
                        }
                        Integer absolute = absoluteEpisodeNumber(
                                local.seasonNumber, local.episodeNumber, localLengths);
                        if (absolute != null) localAbsolute.add(absolute);
                    }
                    Map<Integer, Integer> tmdbCounts = show != null ? show.counts() : Map.of();
                    long tmdbEpisodeTotal = tmdbCounts.entrySet().stream()
                            .filter(e -> e.getKey() != null && e.getKey() > 0 && e.getValue() != null)
                            .mapToLong(Map.Entry::getValue)
                            .sum();
                    long localEpisodeTotal = episodes.stream()
                            .filter(e -> e.seasonNumber != null && e.seasonNumber > 0
                                    && e.episodeNumber != null && e.episodeNumber > 0)
                            .map(e -> (long) e.seasonNumber * 1000 + e.episodeNumber)
                            .distinct()
                            .count();
                    boolean compareAbsolute = isCompleteRun(localEpisodeTotal, tmdbEpisodeTotal);
                    int suppressed = 0;

                    for (Integer sn : seasonNumbers) {
                        TmdbCatalogService.CatalogSeason season =
                                tmdbCatalogService.getSeason(series.tmdbId, sn);
                        if (season == null) continue;
                        // Some TMDb shows number episodes absolutely across seasons
                        // (season 2 starts at 63, season 3 at 137). Then the
                        // catalogue number already is the absolute number.
                        boolean catalogueAbsolute = usesAbsoluteEpisodeNumbers(
                                season.episodes().stream()
                                        .map(TmdbCatalogService.CatalogEpisode::number)
                                        .collect(Collectors.toList()));
                        for (TmdbCatalogService.CatalogEpisode ep : season.episodes()) {
                            Integer absolute = null;
                            if (compareAbsolute && sn != null && sn > 0) {
                                absolute = catalogueAbsolute
                                        ? (ep.number() > 0 ? ep.number() : null)
                                        : absoluteEpisodeNumber(sn, ep.number(), tmdbCounts);
                            }
                            if (absolute != null) {
                                if (localAbsolute.contains(absolute)) {
                                    suppressed++;
                                    continue;
                                }
                            } else if (present.contains((long) sn * 1000 + ep.number())) {
                                continue;
                            }
                            Map<String, Object> item = new LinkedHashMap<>();
                            item.put("id", null);
                            item.put("missing", true);
                            item.put("title", ep.name());
                            item.put("episodeTitle", ep.name());
                            item.put("seriesTitle", decodedTitle);
                            item.put("type", "episode");
                            item.put("seasonNumber", sn);
                            item.put("episodeNumber", ep.number());
                            item.put("contentType", "episode");
                            item.put("airDate", ep.airDate());
                            item.put("airDateDisplay", formatAirDate(ep.airDate()));
                            item.put("stillUrl", ep.stillPath() != null && ep.stillPath().startsWith("/")
                                    ? "https://image.tmdb.org/t/p/w300" + ep.stillPath() : null);
                            boolean future = isFutureDate(ep.airDate());
                            item.put("state", future ? "UNRELEASED"
                                    : (ep.airDate() == null || ep.airDate().isBlank() ? "TBA" : "MISSING"));
                            item.put("description", ep.overview() != null ? ep.overview() : "");
                            item.put("overview", ep.overview());
                            item.put("requestToken", requestToken);
                            item.put("requestKind", requestKind);
                            result.add(item);
                        }
                    }
                    if (suppressed > 0) {
                        LOG.debug("Aligned {} catalogue episode(s) for '{}' by absolute number "
                                + "(library season split differs from TMDb)", suppressed, decodedTitle);
                    }
                }
            } catch (RuntimeException e) {
                LOG.debug("TMDb episode catalogue failed for '{}': {}", decodedTitle, e.getMessage());
            }

            return toJson(result);
        } catch (Exception e) {
            LOG.error("Error fetching episodes for series {}: {}", seriesTitle, e.getMessage(), e);
            return "[]";
        }
    }

    /**
     * Highest episode number present per local season (season 0/specials excluded).
     * Used to translate a local (season, episode) pair into an absolute number when
     * the library's season boundaries differ from the metadata provider's.
     */
    static Map<Integer, Integer> inferLocalSeasonLengths(List<Video> episodes) {
        Map<Integer, Integer> lengths = new HashMap<>();
        if (episodes == null) return lengths;
        for (Video v : episodes) {
            if (v.seasonNumber == null || v.seasonNumber <= 0
                    || v.episodeNumber == null || v.episodeNumber <= 0) {
                continue;
            }
            lengths.merge(v.seasonNumber, v.episodeNumber, Math::max);
        }
        return lengths;
    }

    /**
     * 1-based absolute episode number across seasons, or null when an earlier
     * season has no known length (callers then fall back to slot matching).
     */
    static Integer absoluteEpisodeNumber(int season, int episode, Map<Integer, Integer> seasonLengths) {
        if (season <= 0 || episode <= 0 || seasonLengths == null) return null;
        int offset = 0;
        for (int s = 1; s < season; s++) {
            Integer length = seasonLengths.get(s);
            if (length == null || length <= 0) return null;
            offset += length;
        }
        return offset + episode;
    }

    /**
     * True when a catalogue season numbers its episodes absolutely across the
     * whole show (e.g. S02E01 is numbered 63), which TMDb does for some shows.
     */
    static boolean usesAbsoluteEpisodeNumbers(List<Integer> episodeNumbers) {
        return episodeNumbers != null && !episodeNumbers.isEmpty()
                && episodeNumbers.get(0) != null && episodeNumbers.get(0) != 1;
    }

    /**
     * True when the library holds every episode the metadata provider lists, so a
     * different season split is only a numbering difference, not missing content.
     */
    static boolean isCompleteRun(long localUniqueEpisodes, long catalogueEpisodeTotal) {
        return localUniqueEpisodes > 0 && localUniqueEpisodes == catalogueEpisodeTotal;
    }

    private String formatDateTime(java.time.LocalDateTime dt) {
        if (dt == null) return "";
        java.time.format.DateTimeFormatter formatter = java.time.format.DateTimeFormatter.ofPattern("MMM d, yyyy h:mm a");
        return dt.format(formatter);
    }

}
