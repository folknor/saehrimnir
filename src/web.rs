//! Protocol handler boundary shared by the straumr listener and in-process
//! tests. Keep the request body lazy: bearer checks, concurrency permits
//! and some resource lookups have to run before the first upload read.
use http::{HeaderMap, Method, StatusCode, Uri, header};
use serde::{Serialize, de::DeserializeOwned};
use std::{io, sync::Arc};
use straumr_server::{FinalStatus, web::Reply};
use tokio::io::{AsyncRead, AsyncReadExt};

mod routing;
pub use bytes::Bytes;
pub use routing::{MethodRouter, Next, Router, any, delete, get, patch, post, put};

pub type Request = http::Request<Body>;
pub type Response = http::Response<Body>;
pub struct Json<T>(pub T);
pub struct State<T>(pub T);
pub struct Path<T>(pub T);
pub struct Query<T>(pub T);
pub struct OriginalUri(pub Uri);
pub struct RawQuery(pub Option<String>);
#[derive(Clone)]
pub struct Extension<T>(pub T);

pub enum Body {
    Data(Bytes),
    Reader(Box<dyn AsyncRead + Send + Unpin>, Option<u64>),
    // Straumr owns the handshake response and upgrade state together.
    Upgrade(Box<Reply>),
}

impl Body {
    pub fn empty() -> Self {
        Self::Data(Bytes::new())
    }

    pub fn reader(reader: impl AsyncRead + Unpin + Send + 'static, len: Option<u64>) -> Self {
        Self::Reader(Box::new(reader), len)
    }

    pub async fn bytes(self) -> io::Result<Bytes> {
        to_bytes(self, usize::MAX).await
    }
}

impl<T: Into<Bytes>> From<T> for Body {
    fn from(value: T) -> Self {
        Self::Data(value.into())
    }
}

/// Probe at most one byte past the protocol cap, including chunked uploads.
pub async fn to_bytes(body: Body, cap: usize) -> io::Result<Bytes> {
    let bytes = match body {
        Body::Data(data) => data,
        Body::Reader(reader, _) => {
            let mut data = Vec::new();
            reader
                .take((cap as u64).saturating_add(1))
                .read_to_end(&mut data)
                .await?;
            data.into()
        }
        Body::Upgrade(_) => return Err(io::ErrorKind::InvalidInput.into()),
    };
    if bytes.len() > cap {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

pub trait IntoResponse {
    fn into_response(self) -> Response;
}

impl IntoResponse for Response {
    fn into_response(self) -> Response {
        self
    }
}
impl IntoResponse for Body {
    fn into_response(self) -> Response {
        Response::new(self)
    }
}
impl IntoResponse for () {
    fn into_response(self) -> Response {
        Response::new(Body::empty())
    }
}
impl IntoResponse for StatusCode {
    fn into_response(self) -> Response {
        (self, ()).into_response()
    }
}
impl<R: IntoResponse, E: IntoResponse> IntoResponse for Result<R, E> {
    fn into_response(self) -> Response {
        match self {
            Ok(r) => r.into_response(),
            Err(e) => e.into_response(),
        }
    }
}
impl<R: IntoResponse> IntoResponse for (StatusCode, R) {
    fn into_response(self) -> Response {
        let mut response = self.1.into_response();
        *response.status_mut() = self.0;
        response
    }
}
impl<K, V, const N: usize> IntoResponse for [(K, V); N]
where
    K: TryInto<header::HeaderName>,
    V: TryInto<header::HeaderValue>,
{
    fn into_response(self) -> Response {
        (self, ()).into_response()
    }
}
impl<K, V, const N: usize, R: IntoResponse> IntoResponse for ([(K, V); N], R)
where
    K: TryInto<header::HeaderName>,
    V: TryInto<header::HeaderValue>,
{
    fn into_response(self) -> Response {
        let mut response = self.1.into_response();
        for (k, v) in self.0 {
            let (Ok(k), Ok(v)) = (k.try_into(), v.try_into()) else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            response.headers_mut().insert(k, v);
        }
        response
    }
}
impl<H, R> IntoResponse for (StatusCode, H, R)
where
    (H, R): IntoResponse,
{
    fn into_response(self) -> Response {
        (self.0, (self.1, self.2)).into_response()
    }
}
impl IntoResponse for String {
    fn into_response(self) -> Response {
        (
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            Body::from(self),
        )
            .into_response()
    }
}
impl IntoResponse for &'static str {
    fn into_response(self) -> Response {
        self.to_owned().into_response()
    }
}
impl IntoResponse for Vec<u8> {
    fn into_response(self) -> Response {
        (
            [(header::CONTENT_TYPE, "application/octet-stream")],
            Body::from(self),
        )
            .into_response()
    }
}
impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        match serde_json::to_vec(&self.0) {
            Ok(data) => (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(data),
            )
                .into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

pub(crate) fn reply(response: Response) -> Reply {
    let (parts, body) = response.into_parts();
    let head = || {
        let status = FinalStatus::new(parts.status.as_u16()).expect("final HTTP response");
        let mut head = straumr_server::Response::new(status);
        for (name, value) in &parts.headers {
            // Straumr owns framing, including the announced length of a
            // deliberately truncated reader.
            if name != header::CONTENT_LENGTH {
                head = head.header(name.as_str(), value.as_bytes());
            }
        }
        head
    };
    match body {
        Body::Data(data) => head().body(Vec::from(data)).into(),
        Body::Reader(reader, length) => Reply::tokio(head(), length, reader),
        Body::Upgrade(reply) => *reply,
    }
}

type Rejection = StatusCode;
trait Extract<S>: Sized {
    fn extract(
        state: &S,
        req: &mut Request,
    ) -> impl Future<Output = Result<Self, Rejection>> + Send;
}

macro_rules! part {
    ($ty:ty, $req:ident, $expr:expr) => {
        impl<S: Sync> Extract<S> for $ty {
            async fn extract(_: &S, $req: &mut Request) -> Result<Self, Rejection> {
                Ok($expr)
            }
        }
    };
}
part!(HeaderMap, req, req.headers().clone());
part!(Method, req, req.method().clone());
part!(Uri, req, req.uri().clone());
part!(OriginalUri, req, OriginalUri(req.uri().clone()));
part!(
    RawQuery,
    req,
    RawQuery(req.uri().query().map(str::to_owned))
);
part!(
    crate::connection_id::OptConnId,
    req,
    crate::connection_id::OptConnId(
        req.extensions()
            .get::<crate::connection_id::ConnInfo>()
            .map(|c| c.id)
    )
);
part!(Body, req, std::mem::replace(req.body_mut(), Body::empty()));
part!(
    Request,
    req,
    std::mem::replace(req, Request::new(Body::empty()))
);

impl<S: Clone + Sync> Extract<S> for State<S> {
    async fn extract(state: &S, _: &mut Request) -> Result<Self, Rejection> {
        Ok(Self(state.clone()))
    }
}
impl<S: Sync, T: Clone + Send + Sync + 'static> Extract<S> for Extension<T> {
    async fn extract(_: &S, req: &mut Request) -> Result<Self, Rejection> {
        req.extensions()
            .get::<T>()
            .cloned()
            .map(Self)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}
impl<S: Sync, T: Clone + Send + Sync + 'static> Extract<S> for Option<Extension<T>> {
    async fn extract(_: &S, req: &mut Request) -> Result<Self, Rejection> {
        Ok(req.extensions().get::<T>().cloned().map(Extension))
    }
}
impl<S: Sync, T: DeserializeOwned> Extract<S> for Query<T> {
    async fn extract(_: &S, req: &mut Request) -> Result<Self, Rejection> {
        serde_urlencoded::from_str(req.uri().query().unwrap_or_default())
            .map(Self)
            .map_err(|_| StatusCode::BAD_REQUEST)
    }
}
#[derive(Clone)]
struct Captures(Vec<(String, String)>);

/// Captures are decoded once after matching the encoded path. Most
/// handlers use positional strings, while shared calendar handlers
/// distinguish optional segments by name.
pub(crate) trait FromPath: Sized {
    fn from_path(params: Vec<(String, String)>) -> Option<Self>;
}

impl FromPath for String {
    fn from_path(mut params: Vec<(String, String)>) -> Option<Self> {
        if params.len() != 1 {
            return None;
        }
        params.pop().map(|(_, value)| value)
    }
}

macro_rules! positional {
    ($tuple:ty, $($field:ident),+) => {
        impl FromPath for $tuple {
            fn from_path(params: Vec<(String, String)>) -> Option<Self> {
                let mut values = params.into_iter().map(|(_, v)| v);
                $(let $field = values.next()?;)+
                values.next().is_none().then_some(($($field),+))
            }
        }
    };
}
positional!((String, String), a, b);
positional!((String, String, String), a, b, c);
positional!((String, String, String, String), a, b, c, d);

impl<S: Sync, T: FromPath> Extract<S> for Path<T> {
    async fn extract(_: &S, req: &mut Request) -> Result<Self, Rejection> {
        let Captures(mut params) = req
            .extensions_mut()
            .remove()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        for (_, value) in &mut params {
            if value.contains('%') {
                *value = percent_encoding::percent_decode_str(value)
                    .decode_utf8()
                    .map_err(|_| StatusCode::BAD_REQUEST)?
                    .into_owned();
            }
        }
        T::from_path(params)
            .map(Self)
            .ok_or(StatusCode::BAD_REQUEST)
    }
}

#[derive(Clone, Copy)]
struct Limit(usize);
async fn read_body(req: &mut Request) -> Result<Bytes, Rejection> {
    let cap = req
        .extensions()
        .get::<Limit>()
        .map_or(2 * 1024 * 1024, |l| l.0);
    let body = std::mem::replace(req.body_mut(), Body::empty());
    to_bytes(body, cap).await.map_err(|e| {
        if e.kind() == io::ErrorKind::FileTooLarge {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        }
    })
}
impl<S: Sync> Extract<S> for Bytes {
    async fn extract(_: &S, req: &mut Request) -> Result<Self, Rejection> {
        read_body(req).await
    }
}
impl<S: Sync, T: DeserializeOwned> Extract<S> for Json<T> {
    async fn extract(_: &S, req: &mut Request) -> Result<Self, Rejection> {
        let mime = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if mime != "application/json"
            && !(mime.starts_with("application/") && mime.ends_with("+json"))
        {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        serde_json::from_slice(&read_body(req).await?)
            .map(Self)
            .map_err(|e| {
                if e.is_data() {
                    StatusCode::UNPROCESSABLE_ENTITY
                } else {
                    StatusCode::BAD_REQUEST
                }
            })
    }
}
// A missing media type only means "no JSON" when the body is empty.
// Check the stream itself so chunked requests cannot lose an expect guard.
impl<S: Sync, T: DeserializeOwned> Extract<S> for Option<Json<T>> {
    async fn extract(state: &S, req: &mut Request) -> Result<Self, Rejection> {
        if req.headers().contains_key(header::CONTENT_TYPE) {
            Json::extract(state, req).await.map(Some)
        } else if read_body(req).await?.is_empty() {
            Ok(None)
        } else {
            Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        }
    }
}
impl<S: Sync, T: DeserializeOwned> Extract<S> for Result<Json<T>, StatusCode> {
    async fn extract(state: &S, req: &mut Request) -> Result<Self, Rejection> {
        Ok(Json::extract(state, req).await)
    }
}

impl<S: Sync> Extract<S> for String {
    async fn extract(_: &S, req: &mut Request) -> Result<Self, Rejection> {
        String::from_utf8(read_body(req).await?.into()).map_err(|_| StatusCode::BAD_REQUEST)
    }
}
