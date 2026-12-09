use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use clown_core::ApiError;

#[derive(Debug)]
pub enum AppError {
    Unauthorized,
    Forbidden,
    NotFound(&'static str),
    BadRequest(String),
    Internal(String),
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    pub fn bad(message: impl Into<String>) -> Self {
        AppError::BadRequest(message.into())
    }

    pub fn status(&self) -> StatusCode {
        match self {
            AppError::Unauthorized => StatusCode::UNAUTHORIZED,
            AppError::Forbidden => StatusCode::FORBIDDEN,
            AppError::NotFound(_) => StatusCode::NOT_FOUND,
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The message shown to the caller. Internal details stay in the log.
    pub fn message(&self) -> String {
        match self {
            AppError::Unauthorized => "not signed in".into(),
            AppError::Forbidden => "you do not have access to this".into(),
            AppError::NotFound(what) => format!("{what} not found"),
            AppError::BadRequest(message) => message.clone(),
            AppError::Internal(_) => "internal server error".into(),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if let AppError::Internal(detail) = &self {
            tracing::error!("internal error: {detail}");
        }
        (self.status(), Json(ApiError { error: self.message() })).into_response()
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(e: rusqlite::Error) -> Self {
        AppError::Internal(format!("database: {e}"))
    }
}

impl From<clown_core::doc::DocError> for AppError {
    fn from(e: clown_core::doc::DocError) -> Self {
        AppError::Internal(format!("document: {e}"))
    }
}
