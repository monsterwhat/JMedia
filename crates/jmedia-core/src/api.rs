use serde::Serialize;

/// Standard JMedia API response envelope.
///
/// Java equivalent: `API/ApiResponse.java`. Java annotates the class with
/// `@JsonInclude(NON_NULL)`, so the unused `data`/`error` field is omitted from
/// the wire payload instead of being serialized as `null`.
#[derive(Debug, Serialize)]
pub struct ApiResponse<T> {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl<T> ApiResponse<T> {
    pub fn success(data: T) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    /// `ApiResponse.success(null)` in Java serializes as `{"success":true}`
    /// because the class omits null fields.
    pub fn empty() -> Self {
        Self {
            success: true,
            data: None,
            error: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(message.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_omits_null_error_like_java_non_null_include() {
        let json = serde_json::to_value(ApiResponse::success(42)).expect("serialize");
        assert_eq!(json, serde_json::json!({ "success": true, "data": 42 }));
        assert!(json.get("error").is_none());
    }

    #[test]
    fn error_omits_null_data_like_java_non_null_include() {
        let json = serde_json::to_value(ApiResponse::<()>::error("nope")).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({ "success": false, "error": "nope" })
        );
        assert!(json.get("data").is_none());
    }

    #[test]
    fn empty_success_omits_both_data_and_error() {
        let json = serde_json::to_value(ApiResponse::<()>::empty()).expect("serialize");
        assert_eq!(json, serde_json::json!({ "success": true }));
    }
}
