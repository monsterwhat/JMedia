//! Genre management / seeding REST API.
//!
//! Port of `API/Rest/GenreAPI.java` + `Services/GenreSeedingService.java`:
//!  - `POST /api/genres/seed`
//!  - `POST /api/genres/auto-assign`
//!  - `POST /api/genres/rebuild`
//!  - `GET  /api/genres/stats`
//!  - `GET  /api/genres/validate`
//!
//! Responses are plain JSON maps (not the `{success,data,error}` envelope),
//! matching the Java resource. Background endpoints spawn work on the Tokio
//! runtime and return immediately.
//!
//! Parity note: `GenreSeedingService.autoAssignGenresToVideos` contains an
//! inverted emptiness check (`if (!detectedGenres.isEmpty()) { log "No genres
//! detected"; continue; }`). The observable Java behaviour — detected videos
//! are skipped, videos without detected genres only have their existing
//! `video_genres` rows cleared — is preserved verbatim.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_db::video_repo::{self, GenreSeedingCounts, VideoRow};
use serde_json::json;
use sqlx::SqlitePool;
use tracing::{debug, error, info};

use crate::AppState;
use crate::http::raw_json;

const ICON: &str = "pi pi-tag";

struct GenreDefinition {
    slug: &'static str,
    name: &'static str,
    color: &'static str,
    sort_order: i64,
    parent_slug: Option<&'static str>,
    description: &'static str,
}

const GENRE_HIERARCHY: &[GenreDefinition] = &[
    // Action & Adventure
    GenreDefinition {
        slug: "action",
        name: "Action",
        color: "#ff6b6b",
        sort_order: 1,
        parent_slug: None,
        description: "Fast-paced films with physical conflict, stunts, chases, explosions, and battle sequences.",
    },
    GenreDefinition {
        slug: "action-adventure",
        name: "Action Adventure",
        color: "#ff9800",
        sort_order: 2,
        parent_slug: Some("action"),
        description: "Action films that also include elements of adventure, exploration, and discovery.",
    },
    GenreDefinition {
        slug: "adventure",
        name: "Adventure",
        color: "#4caf50",
        sort_order: 3,
        parent_slug: Some("action-adventure"),
        description: "Films involving exploration, journeys, and the unknown, often in exotic locations.",
    },
    // Comedy
    GenreDefinition {
        slug: "comedy",
        name: "Comedy",
        color: "#8bc34a",
        sort_order: 4,
        parent_slug: None,
        description: "Films designed to make the audience laugh through humor, satire, and entertainment.",
    },
    GenreDefinition {
        slug: "romantic-comedy",
        name: "Romantic Comedy",
        color: "#e91e63",
        sort_order: 5,
        parent_slug: Some("comedy"),
        description: "Comedy films focused on romantic relationships and dating situations.",
    },
    GenreDefinition {
        slug: "action-comedy",
        name: "Action Comedy",
        color: "#ff5722",
        sort_order: 6,
        parent_slug: Some("comedy"),
        description: "Comedy films with action sequences, physical comedy, and adventure elements.",
    },
    // Drama & Romance
    GenreDefinition {
        slug: "drama",
        name: "Drama",
        color: "#3f51b5",
        sort_order: 7,
        parent_slug: None,
        description: "Serious, realistic stories portraying emotional journeys and human conflicts.",
    },
    GenreDefinition {
        slug: "romance",
        name: "Romance",
        color: "#e91e63",
        sort_order: 8,
        parent_slug: Some("drama"),
        description: "Stories centered on romantic relationships and emotional connections.",
    },
    GenreDefinition {
        slug: "historical-drama",
        name: "Historical Drama",
        color: "#795548",
        sort_order: 9,
        parent_slug: Some("drama"),
        description: "Drama set in specific historical periods, often with authentic period details.",
    },
    // Thriller & Mystery
    GenreDefinition {
        slug: "thriller",
        name: "Thriller",
        color: "#9c27b0",
        sort_order: 10,
        parent_slug: None,
        description: "Suspenseful films creating tension, excitement, and anticipation.",
    },
    GenreDefinition {
        slug: "mystery",
        name: "Mystery",
        color: "#673ab7",
        sort_order: 11,
        parent_slug: Some("thriller"),
        description: "Puzzle-like stories involving investigations, clues, and revelations.",
    },
    GenreDefinition {
        slug: "crime",
        name: "Crime",
        color: "#f44336",
        sort_order: 12,
        parent_slug: Some("mystery"),
        description: "Stories focused on criminal activities, investigations, and justice.",
    },
    GenreDefinition {
        slug: "film-noir",
        name: "Film Noir",
        color: "#212121",
        sort_order: 13,
        parent_slug: Some("crime"),
        description: "Dark, stylized crime dramas with cynical heroes and moral ambiguity.",
    },
    // Science Fiction & Fantasy
    GenreDefinition {
        slug: "science-fiction",
        name: "Science Fiction",
        color: "#2196f3",
        sort_order: 14,
        parent_slug: None,
        description: "Futuristic or speculative fiction with advanced technology and space exploration.",
    },
    GenreDefinition {
        slug: "fantasy",
        name: "Fantasy",
        color: "#9c27b0",
        sort_order: 15,
        parent_slug: None,
        description: "Stories with magic, mythology, imaginary creatures, and supernatural elements.",
    },
    GenreDefinition {
        slug: "superhero",
        name: "Superhero",
        color: "#f44336",
        sort_order: 16,
        parent_slug: Some("science-fiction"),
        description: "Stories about characters with extraordinary powers fighting evil forces.",
    },
    // Horror & Supernatural
    GenreDefinition {
        slug: "horror",
        name: "Horror",
        color: "#f44336",
        sort_order: 17,
        parent_slug: None,
        description: "Films designed to frighten, shock, and disgust through supernatural elements.",
    },
    GenreDefinition {
        slug: "psychological-thriller",
        name: "Psychological Thriller",
        color: "#673ab7",
        sort_order: 18,
        parent_slug: Some("thriller"),
        description: "Thrillers focusing on mental and emotional states rather than physical action.",
    },
    GenreDefinition {
        slug: "supernatural-horror",
        name: "Supernatural Horror",
        color: "#795548",
        sort_order: 19,
        parent_slug: Some("horror"),
        description: "Horror films featuring ghosts, demons, and other supernatural entities.",
    },
    // Family & Animation
    GenreDefinition {
        slug: "family",
        name: "Family",
        color: "#4caf50",
        sort_order: 20,
        parent_slug: None,
        description: "Suitable for all ages with positive themes and moral lessons.",
    },
    GenreDefinition {
        slug: "animation",
        name: "Animation",
        color: "#ff9800",
        sort_order: 21,
        parent_slug: Some("family"),
        description: "Films created through drawn, computer-generated, or stop-motion techniques.",
    },
    GenreDefinition {
        slug: "children",
        name: "Children",
        color: "#8bc34a",
        sort_order: 22,
        parent_slug: Some("family"),
        description: "Specifically designed for young children with educational elements.",
    },
    // Documentary & Biography
    GenreDefinition {
        slug: "documentary",
        name: "Documentary",
        color: "#607d8b",
        sort_order: 23,
        parent_slug: None,
        description: "Non-fiction films presenting factual information about real subjects.",
    },
    GenreDefinition {
        slug: "biography",
        name: "Biography",
        color: "#795548",
        sort_order: 24,
        parent_slug: Some("documentary"),
        description: "Documentaries focusing on the life story of a specific person.",
    },
    GenreDefinition {
        slug: "nature-documentary",
        name: "Nature Documentary",
        color: "#4caf50",
        sort_order: 25,
        parent_slug: Some("documentary"),
        description: "Documentaries featuring wildlife, natural environments, and ecosystems.",
    },
    // Sports & Music
    GenreDefinition {
        slug: "sports",
        name: "Sports",
        color: "#ff5722",
        sort_order: 26,
        parent_slug: None,
        description: "Films about athletic competition, sportsmanship, and physical achievement.",
    },
    GenreDefinition {
        slug: "musical",
        name: "Musical",
        color: "#e91e63",
        sort_order: 27,
        parent_slug: Some("family"),
        description: "Films where characters express themselves through songs and dance numbers.",
    },
    // War & Western
    GenreDefinition {
        slug: "war",
        name: "War",
        color: "#f44336",
        sort_order: 28,
        parent_slug: None,
        description: "Films depicting armed conflict and its impact on people.",
    },
    GenreDefinition {
        slug: "western",
        name: "Western",
        color: "#795548",
        sort_order: 29,
        parent_slug: Some("war"),
        description: "Stories set in the American West during the frontier period.",
    },
    // Other Categories
    GenreDefinition {
        slug: "foreign",
        name: "Foreign",
        color: "#9c27b0",
        sort_order: 30,
        parent_slug: None,
        description: "Films produced outside the Hollywood/English-speaking mainstream.",
    },
    GenreDefinition {
        slug: "independent",
        name: "Independent",
        color: "#607d8b",
        sort_order: 31,
        parent_slug: None,
        description: "Films produced outside the major studio system with limited budgets.",
    },
    GenreDefinition {
        slug: "experimental",
        name: "Experimental",
        color: "#673ab7",
        sort_order: 32,
        parent_slug: None,
        description: "Avant-garde films testing cinematic boundaries and conventions.",
    },
];

// ---------------------------------------------------------------- metadata heuristics

fn genre_keywords(slug: &str) -> Vec<&str> {
    match slug {
        "action" => vec!["action", "fight", "battle", "war", "combat"],
        "comedy" => vec!["comedy", "funny", "humor", "laugh"],
        "drama" => vec!["drama", "emotional", "serious", "life"],
        "thriller" => vec!["thriller", "suspense", "tension", "mystery"],
        "horror" => vec!["horror", "scary", "fear", "terror"],
        "science-fiction" => vec!["sci-fi", "future", "space", "alien"],
        "fantasy" => vec!["fantasy", "magic", "myth", "dragon"],
        "romance" => vec!["romance", "love", "relationship", "dating"],
        "family" => vec!["family", "kids", "children", "all ages"],
        "documentary" => vec!["documentary", "real", "true", "explore"],
        "animation" => vec!["animation", "cartoon", "animated", "drawn"],
        "sports" => vec!["sport", "team", "game", "athlete"],
        "musical" => vec!["musical", "song", "dance", "music"],
        "war" => vec!["war", "battle", "soldier", "army"],
        "western" => vec!["western", "cowboy", "frontier", "west"],
        "crime" => vec!["crime", "murder", "detective", "police"],
        _ => vec![slug],
    }
}

fn matches_genre(def_slug: &str, title: &str, description: &str, video_type: &str) -> bool {
    for keyword in genre_keywords(def_slug) {
        if title.contains(keyword) || description.contains(keyword) {
            return true;
        }
    }
    match def_slug {
        "science-fiction" => {
            title.contains("sci")
                || title.contains("space")
                || title.contains("future")
                || description.contains("technology")
        }
        "fantasy" => {
            title.contains("magic")
                || title.contains("dragon")
                || title.contains("wizard")
                || title.contains("kingdom")
        }
        "romance" => {
            video_type == "romantic comedy"
                || title.contains("love")
                || description.contains("relationship")
        }
        "documentary" => {
            video_type.contains("documentary")
                || description.contains("documentary")
                || description.contains("explore")
        }
        "animation" => {
            video_type.contains("animated")
                || title.contains("cartoon")
                || description.contains("animated")
        }
        "musical" => {
            title.contains("musical")
                || description.contains("song")
                || description.contains("dance")
        }
        "western" => {
            title.contains("west")
                || description.contains("cowboy")
                || description.contains("frontier")
        }
        _ => false,
    }
}

/// `GenreSeedingService.detectGenresFromMetadata` (title/description/type lowercased,
/// hierarchy order, capped at 3 slugs).
fn detect_genres_from_metadata(video: &VideoRow) -> Vec<String> {
    let title = video.title.as_deref().unwrap_or("").to_lowercase();
    let description = video.description.as_deref().unwrap_or("").to_lowercase();
    let video_type = video.video_type.as_deref().unwrap_or("").to_lowercase();
    let mut genres: Vec<String> = Vec::new();
    for def in GENRE_HIERARCHY {
        if matches_genre(def.slug, &title, &description, &video_type) {
            genres.push(def.slug.to_string());
        }
    }
    genres.truncate(3);
    genres
}

// ---------------------------------------------------------------- service

pub async fn seed_genre_hierarchy(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    info!("Starting genre hierarchy seeding");
    let mut created: i64 = 0;
    let mut updated: i64 = 0;
    for def in GENRE_HIERARCHY {
        let existing = video_repo::find_genre_by_slug(pool, def.slug).await?;
        match existing {
            None => {
                let parent_id = match def.parent_slug {
                    Some(parent_slug) => video_repo::find_genre_by_slug(pool, parent_slug)
                        .await?
                        .map(|g| g.id),
                    None => None,
                };
                video_repo::insert_seeded_genre(
                    pool,
                    def.name,
                    def.slug,
                    def.description,
                    def.color,
                    ICON,
                    def.sort_order,
                    parent_id,
                )
                .await?;
                created += 1;
                debug!("Created genre: {}", def.name);
            }
            Some(genre) => {
                // Java only reassigns the parent when the definition has a parent slug;
                // root definitions leave any existing parent untouched.
                let parent_update = match def.parent_slug {
                    Some(parent_slug) => Some(
                        video_repo::find_genre_by_slug(pool, parent_slug)
                            .await?
                            .map(|g| g.id),
                    ),
                    None => None,
                };
                video_repo::update_seeded_genre(
                    pool,
                    genre.id,
                    def.name,
                    def.description,
                    def.color,
                    ICON,
                    def.sort_order,
                    parent_update,
                )
                .await?;
                updated += 1;
                debug!("Updated genre: {}", def.name);
            }
        }
    }
    info!(
        "Genre hierarchy seeding completed. Created: {}, Updated: {}",
        created, updated
    );
    Ok(())
}

enum AssignOutcome {
    Skipped,
    Processed { assigned: i64 },
}

async fn assign_genres_for_video(
    pool: &SqlitePool,
    video: &VideoRow,
) -> Result<AssignOutcome, sqlx::Error> {
    let detected = detect_genres_from_metadata(video);
    // Parity with Java's inverted emptiness check: detected videos are skipped,
    // and the remaining branch only clears assignments of undetected videos.
    if !detected.is_empty() {
        return Ok(AssignOutcome::Skipped);
    }
    video_repo::delete_video_genres_for_video(pool, video.id).await?;
    let mut assigned = 0i64;
    for (i, slug) in detected.iter().enumerate() {
        if let Some(genre) = video_repo::find_genre_by_slug(pool, slug).await? {
            let relevance = 1.0 - (i as f64) * 0.1;
            video_repo::insert_video_genre(pool, video.id, genre.id, relevance, i as i64).await?;
            assigned += 1;
        }
    }
    Ok(AssignOutcome::Processed { assigned })
}

pub async fn auto_assign_genres_to_videos(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    info!("Starting automatic genre assignment to videos");
    let videos = video_repo::list_videos_for_genre_seeding(pool).await?;
    let total = videos.len();
    let mut processed: i64 = 0;
    let mut assigned: i64 = 0;
    for video in &videos {
        match assign_genres_for_video(pool, video).await {
            Ok(AssignOutcome::Skipped) => {
                debug!(
                    "No genres detected for video: {}",
                    video.title.clone().unwrap_or_default()
                );
                processed += 1;
            }
            Ok(AssignOutcome::Processed { assigned: n }) => {
                processed += 1;
                assigned += n;
                if processed % 20 == 0 {
                    info!("Processed {} of {} videos", processed, total);
                }
            }
            Err(e) => {
                error!("Error assigning genres to video: {}: {}", video.id, e);
            }
        }
    }
    info!(
        "Genre assignment completed. Processed: {}, Assignments made: {}",
        processed, assigned
    );
    Ok(())
}

fn format_genre_stats(counts: &GenreSeedingCounts) -> String {
    format!(
        "Genres: {} (Parent: {}, Child: {}), Videos with genres: {}, Total assignments: {}",
        counts.total_genres,
        counts.parent_genres,
        counts.child_genres,
        counts.videos_with_genres,
        counts.total_assignments
    )
}

pub async fn get_genre_seeding_stats(pool: &SqlitePool) -> String {
    match video_repo::genre_seeding_counts(pool).await {
        Ok(counts) => format_genre_stats(&counts),
        Err(e) => {
            error!("Error getting genre stats: {}", e);
            "Statistics unavailable".to_string()
        }
    }
}

async fn rebuild_inner(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    video_repo::delete_all_video_genres(pool).await?;
    video_repo::delete_all_genres(pool).await?;
    seed_genre_hierarchy(pool).await?;
    auto_assign_genres_to_videos(pool).await?;
    Ok(())
}

pub async fn rebuild_genre_system(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    info!("Starting complete genre system rebuild");
    match rebuild_inner(pool).await {
        Ok(()) => {
            info!("Genre system rebuild completed successfully");
            Ok(())
        }
        Err(e) => {
            error!("Error rebuilding genre system: {}", e);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------- HTTP handlers

fn genre_error(status: StatusCode, message: String) -> Response {
    (status, Json(json!({ "success": false, "error": message }))).into_response()
}

/// `POST /api/genres/seed`
pub async fn seed_genres(State(state): State<AppState>) -> Response {
    match seed_genre_hierarchy(&state.video_db).await {
        Ok(()) => {
            let stats = get_genre_seeding_stats(&state.video_db).await;
            raw_json(json!({
                "success": true,
                "message": "Genre hierarchy seeded successfully",
                "stats": stats,
            }))
        }
        Err(e) => {
            error!("Error seeding genre hierarchy: {}", e);
            genre_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// `POST /api/genres/auto-assign`
pub async fn auto_assign_genres(State(state): State<AppState>) -> Response {
    let pool = state.video_db.clone();
    tokio::spawn(async move {
        match auto_assign_genres_to_videos(&pool).await {
            Ok(()) => info!("Genre auto-assignment completed"),
            Err(e) => error!("Error in auto-assign genres: {}", e),
        }
    });
    raw_json(json!({
        "success": true,
        "message": "Genre auto-assignment started in background",
    }))
}

/// `POST /api/genres/rebuild`
pub async fn rebuild_genres(State(state): State<AppState>) -> Response {
    let pool = state.video_db.clone();
    tokio::spawn(async move {
        match rebuild_genre_system(&pool).await {
            Ok(()) => info!("Genre system rebuild completed"),
            Err(e) => error!("Error rebuilding genre system: {}", e),
        }
    });
    raw_json(json!({
        "success": true,
        "message": "Genre system rebuild started in background",
    }))
}

/// `GET /api/genres/stats`
pub async fn get_genre_stats(State(state): State<AppState>) -> Response {
    let stats = get_genre_seeding_stats(&state.video_db).await;
    raw_json(json!({ "success": true, "stats": stats }))
}

/// `GET /api/genres/validate`
pub async fn validate_genres() -> Response {
    raw_json(json!({
        "success": true,
        "validation": {
            "orphanedGenres": "[]",
            "unassignedVideos": "[]",
            "duplicateAssignments": "[]",
            "recommendations": [
                "Review auto-assigned genres for accuracy",
                "Consider adding missing genres from user feedback",
                "Update genre hierarchy based on content trends",
            ],
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hierarchy_has_32_uniques_with_resolvable_parents() {
        assert_eq!(GENRE_HIERARCHY.len(), 32);
        let mut slugs: Vec<&str> = GENRE_HIERARCHY.iter().map(|d| d.slug).collect();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), 32);
        let mut orders: Vec<i64> = GENRE_HIERARCHY.iter().map(|d| d.sort_order).collect();
        orders.sort_unstable();
        orders.dedup();
        assert_eq!(orders.len(), 32);
        for def in GENRE_HIERARCHY {
            if let Some(parent) = def.parent_slug {
                let parent_def = GENRE_HIERARCHY
                    .iter()
                    .find(|d| d.slug == parent)
                    .expect("parent slug must exist");
                assert!(parent_def.sort_order < def.sort_order);
            }
        }
        let roots = GENRE_HIERARCHY
            .iter()
            .filter(|d| d.parent_slug.is_none())
            .count();
        assert_eq!(roots, 14);
        assert_eq!(GENRE_HIERARCHY.len() - roots, 18);
    }

    #[test]
    fn keywords_cover_known_and_default_slugs() {
        assert_eq!(
            genre_keywords("action"),
            vec!["action", "fight", "battle", "war", "combat"]
        );
        assert_eq!(genre_keywords("experimental"), vec!["experimental"]);
        assert_eq!(genre_keywords("superhero"), vec!["superhero"]);
    }

    #[test]
    fn detection_uses_keywords_special_cases_and_caps_at_three() {
        let action = VideoRow {
            title: Some("Action Battle Space Love".to_string()),
            video_type: Some("movie".to_string()),
            ..VideoRow::default()
        };
        let detected = detect_genres_from_metadata(&action);
        assert_eq!(detected.len(), 3);
        assert_eq!(detected[0], "action");
        assert_eq!(detected[1], "romance");
        assert_eq!(detected[2], "science-fiction");
        // "war" would also match ("battle") but is cut by the three-genre cap.
        assert!(!detected.contains(&"war".to_string()));

        let space = VideoRow {
            title: Some("Epic Space Adventure".to_string()),
            ..VideoRow::default()
        };
        let detected = detect_genres_from_metadata(&space);
        assert!(detected.contains(&"science-fiction".to_string()));

        let romance = VideoRow {
            title: Some("A Love Story".to_string()),
            description: Some("A relationship drama".to_string()),
            ..VideoRow::default()
        };
        let detected = detect_genres_from_metadata(&romance);
        assert!(detected.contains(&"romance".to_string()));
        assert!(detected.contains(&"drama".to_string()));

        let cartoon = VideoRow {
            title: Some("Cartoon Kids".to_string()),
            video_type: Some("movie".to_string()),
            ..VideoRow::default()
        };
        let detected = detect_genres_from_metadata(&cartoon);
        assert!(detected.contains(&"animation".to_string()));
        assert!(detected.contains(&"family".to_string()));

        let quiet = VideoRow {
            title: Some("Quiet Film".to_string()),
            description: Some("Nothing special".to_string()),
            video_type: Some("movie".to_string()),
            ..VideoRow::default()
        };
        assert!(detect_genres_from_metadata(&quiet).is_empty());
    }

    #[test]
    fn stats_format_matches_java_string() {
        let counts = GenreSeedingCounts {
            total_genres: 32,
            parent_genres: 14,
            child_genres: 18,
            videos_with_genres: 4,
            total_assignments: 7,
        };
        assert_eq!(
            format_genre_stats(&counts),
            "Genres: 32 (Parent: 14, Child: 18), Videos with genres: 4, Total assignments: 7"
        );
    }
}
