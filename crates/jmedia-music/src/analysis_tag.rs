//! Codec for persisting `SongAnalysis` data inside audio file tags
//! (port of `Utils/SongAnalysisTagCodec.java`).
//!
//! The analysis is serialized to a compact JSON envelope, gzip-compressed and
//! Base64-encoded into a single string stored in a custom tag field:
//! - ID3v2 (MP3, WAV): TXXX frame with description `JMEDIA_ANALYSIS`
//! - MP4/M4A: freeform (`----`) atom `----:com.jmedia:JMEDIA_ANALYSIS`
//! - Vorbis comments (FLAC, OGG): field `JMEDIA_ANALYSIS`

use std::io::{Read, Write};

use base64::Engine;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde_json::Value;
use tracing::{debug, warn};

/// Envelope version marker.
const VERSION: i64 = 1;

/// Generic custom-field key used for Vorbis comment style tags.
pub const FIELD_KEY: &str = "JMEDIA_ANALYSIS";

/// MP4 freeform atom issuer/descriptor parts of the atom id.
pub const MP4_ISSUER: &str = "com.jmedia";
pub const MP4_DESCRIPTOR: &str = "JMEDIA_ANALYSIS";

/// ID3v2 TXXX description identifying our analysis frame.
pub const ID3_TXXX_DESCRIPTION: &str = "JMEDIA_ANALYSIS";

/// Upper bound for the embedded payload; larger payloads are skipped.
const MAX_PAYLOAD_CHARS: usize = 4_000_000;

/// Persisted analysis columns as needed by `encode` (raw JSON text after
/// `GzipJsonConverter` decoding).
#[derive(Debug, Clone, Default)]
pub struct AnalysisTagSource {
    pub completed: bool,
    pub beat_times_json: Option<String>,
    pub segment_features_json: Option<String>,
    pub similar_beats_json: Option<String>,
    pub beat_metadata_json: Option<String>,
    pub beat_count: Option<i64>,
    pub average_bpm: Option<f64>,
    pub analysis_timestamp: Option<i64>,
}

/// Decoded payload representation (`SongAnalysisTagCodec.decode` fields).
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAnalysis {
    pub beat_times_json: String,
    pub segment_features_json: String,
    pub similar_beats_json: String,
    pub beat_metadata_json: String,
    pub beat_count: i64,
    pub average_bpm: f64,
    pub analysis_timestamp: i64,
}

fn parse_beat_times(json: Option<&str>) -> Vec<f64> {
    let Some(text) = json.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.as_f64() {
            Some(v) if v.is_finite() => out.push(v),
            _ => return Vec::new(),
        }
    }
    out
}

fn parse_raw_or_empty_array(json: Option<&str>) -> Value {
    if let Some(text) = json.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(value) = serde_json::from_str::<Value>(text)
    {
        return value;
    }
    Value::Array(Vec::new())
}

/// Encodes a COMPLETED analysis into a gzip+base64 JSON payload.
/// Returns `None` when there is nothing meaningful to embed or on any error.
pub fn encode(source: &AnalysisTagSource) -> Option<String> {
    if !source.completed {
        return None;
    }
    let beat_count = source.beat_count.unwrap_or(0);
    let average_bpm = source.average_bpm.unwrap_or(0.0);
    let timestamp = source.analysis_timestamp.unwrap_or(0);
    let beat_times = parse_beat_times(source.beat_times_json.as_deref());
    let beat_times_json = serde_json::to_string(&beat_times).ok()?;
    let segment_features = parse_raw_or_empty_array(source.segment_features_json.as_deref());
    let similar_beats = parse_raw_or_empty_array(source.similar_beats_json.as_deref());
    let beat_metadata = parse_raw_or_empty_array(source.beat_metadata_json.as_deref());

    let average_bpm_json =
        serde_json::to_string(&average_bpm).unwrap_or_else(|_| "0.0".to_string());
    let envelope = format!(
        "{{\"v\":{VERSION},\"beatCount\":{beat_count},\"averageBpm\":{average_bpm_json},\"timestamp\":{timestamp},\"beatTimes\":{beat_times_json},\"segmentFeatures\":{},\"similarBeats\":{},\"beatMetadata\":{}}}",
        serde_json::to_string(&segment_features).unwrap_or_else(|_| "[]".to_string()),
        serde_json::to_string(&similar_beats).unwrap_or_else(|_| "[]".to_string()),
        serde_json::to_string(&beat_metadata).unwrap_or_else(|_| "[]".to_string()),
    );

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    if let Err(e) = encoder.write_all(envelope.as_bytes()) {
        warn!("[SongAnalysisTagCodec] Failed to compress analysis: {}", e);
        return None;
    }
    let gzipped = match encoder.finish() {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(
                "[SongAnalysisTagCodec] Failed to finish analysis gzip stream: {}",
                e
            );
            return None;
        }
    };
    let payload = base64::engine::general_purpose::STANDARD.encode(gzipped);
    if payload.len() > MAX_PAYLOAD_CHARS {
        debug!(
            "[SongAnalysisTagCodec] Encoded analysis payload too large ({} chars), skipping tag embedding",
            payload.len()
        );
        return None;
    }
    Some(payload)
}

/// Jackson `JsonNode.asInt(int defaultValue)` subset used by the codec.
fn jackson_as_i64(node: Option<&Value>, default: i64) -> i64 {
    match node {
        None | Some(Value::Null) => default,
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        _ => default,
    }
}

/// Jackson `JsonNode.asDouble(double defaultValue)` subset used by the codec.
fn jackson_as_f64(node: Option<&Value>, default: f64) -> f64 {
    match node {
        None | Some(Value::Null) => default,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(default),
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => default,
    }
}

/// Jackson `JsonNode.path(name).toString()`: compact JSON, empty string for a
/// missing (MissingNode) field.
fn path_to_string(root: &Value, name: &str) -> String {
    match root.get(name) {
        Some(value) => value.to_string(),
        None => String::new(),
    }
}

/// Decodes a payload produced by [`encode`] back into a COMPLETED analysis
/// representation (no id/song). Returns `None` on any failure.
pub fn decode(payload: &str) -> Option<DecodedAnalysis> {
    if payload.trim().is_empty() {
        return None;
    }
    let compressed = match base64::engine::general_purpose::STANDARD.decode(payload) {
        Ok(bytes) => bytes,
        Err(e) => {
            debug!(
                "[SongAnalysisTagCodec] Invalid base64 analysis payload: {}",
                e
            );
            return None;
        }
    };
    let mut decoder = GzDecoder::new(compressed.as_slice());
    let mut json_bytes = Vec::new();
    if let Err(e) = decoder.read_to_end(&mut json_bytes) {
        debug!(
            "[SongAnalysisTagCodec] Failed to decompress analysis payload: {}",
            e
        );
        return None;
    }
    let root: Value = match serde_json::from_slice(&json_bytes) {
        Ok(v) => v,
        Err(e) => {
            debug!(
                "[SongAnalysisTagCodec] Failed to parse analysis payload JSON: {}",
                e
            );
            return None;
        }
    };
    if !root.is_object() {
        return None;
    }
    let beat_times_json = match root.get("beatTimes") {
        Some(Value::Array(items)) => {
            serde_json::to_string(items).unwrap_or_else(|_| "[]".to_string())
        }
        _ => "[]".to_string(),
    };
    Some(DecodedAnalysis {
        beat_times_json,
        beat_count: jackson_as_i64(root.get("beatCount"), 0),
        average_bpm: jackson_as_f64(root.get("averageBpm"), 0.0),
        analysis_timestamp: jackson_as_i64(root.get("timestamp"), 0),
        segment_features_json: path_to_string(&root, "segmentFeatures"),
        similar_beats_json: path_to_string(&root, "similarBeats"),
        beat_metadata_json: path_to_string(&root, "beatMetadata"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encode_then_decode_round_trip() {
        let source = AnalysisTagSource {
            completed: true,
            beat_times_json: Some("[0.5, 1.0, 1.5]".to_string()),
            segment_features_json: Some("[[0.1, 0.2]]".to_string()),
            similar_beats_json: Some("{\"0\": [1, 2]}".to_string()),
            beat_metadata_json: Some("[{\"index\": 0, \"time\": 0.5}]".to_string()),
            beat_count: Some(3),
            average_bpm: Some(120.0),
            analysis_timestamp: Some(1_700_000_000_000),
        };
        let payload = encode(&source).expect("payload");
        let decoded = decode(&payload).expect("decoded");
        assert_eq!(decoded.beat_count, 3);
        assert_eq!(decoded.average_bpm, 120.0);
        assert_eq!(decoded.analysis_timestamp, 1_700_000_000_000);
        assert_eq!(decoded.beat_times_json, "[0.5,1.0,1.5]");
        assert_eq!(decoded.segment_features_json, "[[0.1,0.2]]");
        assert_eq!(decoded.similar_beats_json, "{\"0\":[1,2]}");
        assert!(decoded.beat_metadata_json.contains("\"index\":0"));
    }

    #[test]
    fn encode_requires_completed_and_decode_rejects_garbage() {
        assert!(encode(&AnalysisTagSource::default()).is_none());
        assert!(decode("").is_none());
        assert!(decode("!!!not-base64!!!").is_none());
        let not_gzip = base64::engine::general_purpose::STANDARD.encode(b"no gzip");
        assert!(decode(&not_gzip).is_none());
    }

    #[test]
    fn invalid_raw_json_falls_back_to_empty_arrays() {
        let source = AnalysisTagSource {
            completed: true,
            segment_features_json: Some("not json".to_string()),
            ..Default::default()
        };
        let payload = encode(&source).unwrap();
        let decoded = decode(&payload).unwrap();
        assert_eq!(decoded.segment_features_json, "[]");
        assert_eq!(decoded.similar_beats_json, "[]");
        assert_eq!(decoded.beat_metadata_json, "[]");
        assert_eq!(decoded.beat_times_json, "[]");
        assert_eq!(decoded.beat_count, 0);
        assert_eq!(decoded.average_bpm, 0.0);
        assert_eq!(decoded.analysis_timestamp, 0);
    }

    #[test]
    fn envelope_json_shape_matches_java_field_names() {
        let source = AnalysisTagSource {
            completed: true,
            ..Default::default()
        };
        let payload = encode(&source).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .unwrap();
        let mut decoder = GzDecoder::new(bytes.as_slice());
        let mut json = String::new();
        decoder.read_to_string(&mut json).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["v"], json!(1));
        assert_eq!(value["beatCount"], json!(0));
        assert_eq!(value["averageBpm"], json!(0.0));
        assert_eq!(value["timestamp"], json!(0));
        assert_eq!(value["beatTimes"], json!([]));
    }
}
