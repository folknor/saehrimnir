//! Match the path before choosing a verb. In particular a GET wildcard
//! (discovery) must never capture a POST-only resource. Group middleware
//! travels with its routes when mounting EWS and anonymous upload URLs.
use super::*;
use std::pin::Pin;

type Task = Pin<Box<dyn Future<Output = Response> + Send>>;
type Endpoint<S> = Arc<dyn Fn(S, Request) -> Task + Send + Sync>;
type Layer = Arc<dyn Fn(Request, Next) -> Task + Send + Sync>;

pub struct Next {
    layers: Vec<Layer>,
    endpoint: Endpoint<()>,
}

impl Next {
    pub async fn run(mut self, req: Request) -> Response {
        match self.layers.pop() {
            Some(layer) => layer(req, self).await,
            None => (self.endpoint)((), req).await,
        }
    }
}

pub trait Handler<S, Args> {
    fn endpoint(self) -> Endpoint<S>;
}

// Erase the typed handler only once, at registration. Arguments are read
// in declaration order and only the final extractor consumes the body.
macro_rules! handler {
    ($($arg:ident),*) => {
        impl<S, Func, Fut, R, $($arg,)*> Handler<S, ($($arg,)*)> for Func
        where
            Func: Fn($($arg),*) -> Fut + Send + Sync + 'static,
            Fut: Future<Output=R> + Send + 'static,
            R: IntoResponse,
            S: Send + Sync + 'static,
            $($arg: Extract<S> + Send + 'static,)*
        {
            fn endpoint(self) -> Endpoint<S> {
                let f = Arc::new(self);
                #[allow(unused_mut, unused_variables)]
                Arc::new(move |state, mut req| {
                    let f = Arc::clone(&f);
                    Box::pin(async move {
                        f($(match $arg::extract(&state, &mut req).await {
                            Ok(value) => value,
                            Err(status) => return status.into_response(),
                        }),*).await.into_response()
                    })
                })
            }
        }
    }
}
handler!();
handler!(A);
handler!(A, B);
handler!(A, B, C);
handler!(A, B, C, D);
handler!(A, B, C, D, E);
handler!(A, B, C, D, E, F);
handler!(A, B, C, D, E, F, G);

#[derive(Clone)]
pub struct MethodRouter<S> {
    handlers: Vec<(Option<Method>, Endpoint<S>)>,
    layers: Vec<Layer>,
    limit: Limit,
}

macro_rules! method {
    ($name:ident,$method:expr) => {
        pub fn $name<S, A>(f: impl Handler<S, A>) -> MethodRouter<S> {
            MethodRouter {
                handlers: vec![($method, f.endpoint())],
                layers: vec![],
                limit: Limit(2 * 1024 * 1024),
            }
        }
        impl<S> MethodRouter<S> {
            pub fn $name<A>(mut self, f: impl Handler<S, A>) -> Self {
                self.handlers.push(($method, f.endpoint()));
                self
            }
        }
    };
}
method!(get, Some(Method::GET));
method!(post, Some(Method::POST));
method!(put, Some(Method::PUT));
method!(patch, Some(Method::PATCH));
method!(delete, Some(Method::DELETE));
method!(any, None);

impl<S: Clone + Send + Sync + 'static> MethodRouter<S> {
    fn bind(self, state: &Arc<S>) -> MethodRouter<()> {
        let handlers = self
            .handlers
            .into_iter()
            .map(|(method, handler)| {
                let state = Arc::clone(state);
                let bound: Endpoint<()> = Arc::new(move |_, req| handler((*state).clone(), req));
                (method, bound)
            })
            .collect();
        MethodRouter {
            handlers,
            layers: self.layers,
            limit: self.limit,
        }
    }

    pub fn max_body(mut self, cap: usize) -> Self {
        self.limit = Limit(cap);
        self
    }

    pub fn wrap<F: Future<Output = Response> + Send + 'static>(
        mut self,
        layer: impl Fn(Request, Next) -> F + Send + Sync + 'static,
    ) -> Self {
        self.layers
            .push(Arc::new(move |req, next| Box::pin(layer(req, next))));
        self
    }
}

#[derive(Clone, Default)]
struct Table<S> {
    routes: Vec<(&'static str, MethodRouter<S>)>,
    fallback: Option<MethodRouter<S>>,
    index: matchit::Router<usize>,
}
#[derive(Clone)]
pub struct Router<S = ()>(Arc<Table<S>>);

impl<S> Default for Router<S> {
    fn default() -> Self {
        Self(Arc::new(Table {
            routes: Vec::new(),
            fallback: None,
            index: matchit::Router::new(),
        }))
    }
}

impl<S: Clone + Send + Sync + 'static> Router<S> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn route(mut self, path: &'static str, methods: MethodRouter<S>) -> Self {
        let table = Arc::make_mut(&mut self.0);
        table
            .index
            .insert(path, table.routes.len())
            .expect("unique route");
        table.routes.push((path, methods));
        self
    }

    pub fn fallback(mut self, methods: MethodRouter<S>) -> Self {
        Arc::make_mut(&mut self.0).fallback = Some(methods);
        self
    }

    pub fn merge(mut self, other: Self) -> Self {
        let other = Arc::unwrap_or_clone(other.0);
        for (path, methods) in other.routes {
            self = self.route(path, methods);
        }
        let table = Arc::make_mut(&mut self.0);
        if let Some(fallback) = other.fallback {
            assert!(
                table.fallback.replace(fallback).is_none(),
                "duplicate fallback"
            );
        }
        self
    }

    pub fn with_state(self, state: S) -> Router {
        let table = Arc::unwrap_or_clone(self.0);
        let state = Arc::new(state);
        Router(Arc::new(Table {
            routes: table
                .routes
                .into_iter()
                .map(|(p, r)| (p, r.bind(&state)))
                .collect(),
            fallback: table.fallback.map(|r| r.bind(&state)),
            index: table.index,
        }))
    }

    pub fn max_body(mut self, cap: usize) -> Self {
        for (_, methods) in &mut Arc::make_mut(&mut self.0).routes {
            methods.limit = Limit(cap);
        }
        self
    }
}

impl Router {
    pub fn wrap<F: Future<Output = Response> + Send + 'static>(
        mut self,
        layer: impl Fn(Request, Next) -> F + Send + Sync + 'static,
    ) -> Self {
        let layer: Layer = Arc::new(move |req, next| Box::pin(layer(req, next)));
        let table = Arc::make_mut(&mut self.0);
        for methods in table
            .routes
            .iter_mut()
            .map(|(_, r)| r)
            .chain(&mut table.fallback)
        {
            methods.layers.push(Arc::clone(&layer));
        }
        self
    }

    pub fn extension<T: Clone + Send + Sync + 'static>(self, value: T) -> Self {
        self.wrap(move |mut req, next| {
            req.extensions_mut().insert(value.clone());
            next.run(req)
        })
    }

    /// Run an in-process request through the listener's protocol stack.
    pub async fn oneshot(self, req: Request) -> Result<Response, std::convert::Infallible> {
        Ok(self.dispatch(req).await)
    }

    pub(crate) async fn dispatch(&self, mut req: Request) -> Response {
        let methods = match self.0.index.at(req.uri().path()) {
            Ok(m) => {
                let params = m
                    .params
                    .iter()
                    .map(|(key, raw)| (key.to_owned(), raw.to_owned()))
                    .collect();
                let methods = &self.0.routes[*m.value].1;
                req.extensions_mut().insert(Captures(params));
                methods
            }
            Err(_) => match &self.0.fallback {
                Some(r) => r,
                None => return StatusCode::NOT_FOUND.into_response(),
            },
        };
        let method = if req.method() == Method::HEAD {
            &Method::GET
        } else {
            req.method()
        };
        let endpoint = methods
            .handlers
            .iter()
            .find(|(m, _)| m.as_ref().is_none_or(|m| m == method))
            .map(|(_, f)| Arc::clone(f))
            .unwrap_or_else(|| {
                let allow = methods
                    .handlers
                    .iter()
                    .filter_map(|(m, _)| m.as_ref())
                    .map(|m| {
                        if m == Method::GET {
                            "GET,HEAD"
                        } else {
                            m.as_str()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                Arc::new(move |_, _| {
                    let response = (
                        StatusCode::METHOD_NOT_ALLOWED,
                        [(header::ALLOW, allow.clone())],
                    )
                        .into_response();
                    Box::pin(async move { response })
                })
            });
        req.extensions_mut().insert(methods.limit);
        Next {
            layers: methods.layers.clone(),
            endpoint,
        }
        .run(req)
        .await
    }
}
