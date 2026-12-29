//! What the handlers share, and the router they are put together in.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::{middleware, Router};
use tokio::runtime::Handle;

use opentag_core::config::audit::AuditLog;
use opentag_core::config::reader::ConfigReader;
use opentag_core::config::writes::ConfigWriter;
#[cfg(feature = "writes")]
use opentag_core::writes::service::{WriteService, ACCOUNT_CHANGED};

use crate::answer::Problem;
use crate::auth::Auth;
use crate::guard;
use crate::jobs::Jobs;
use crate::live::{LiveCfg, LiveHub};
use crate::refusals::RefusalLog;
use crate::routes;
use crate::routes::devices::probe::Identities;
use crate::view::EngineView;

/// The state of the API: the one `State` of every handler.
pub(crate) type App = Arc<AppState>;

pub(crate) struct AppState {
    /// The running engine.
    pub view: Arc<dyn EngineView>,
    pub auth: Arc<Auth>,
    /// Every change and every action, with who made it.
    pub audit: Arc<AuditLog>,
    /// The configuration on disk; `None`: the API was started without a directory.
    config: Option<Config>,
    pub refusals: RefusalLog,
    /// The body cap of the import routes.
    pub import_max: usize,
    pub live: Arc<LiveHub>,
    pub cors_origins: Vec<String>,
    pub identities: Identities,
    /// The long actions that were asked for with `Prefer: respond-async` (D-784).
    pub jobs: Jobs,
    /// Where the requests run that change something; `None`: where the API does.
    pub engine: Option<Handle>,
    /// The write pipeline (RFC 0002); `None` when the engine gave none.
    #[cfg(feature = "writes")]
    pub writes: Option<Arc<WriteService>>,
}

struct Config {
    reader: ConfigReader,
    writer: ConfigWriter,
}

impl Config {
    /// The writer asks the drivers of the engine about the tags and the devices it changes.
    fn new(dir: PathBuf, view: &Arc<dyn EngineView>) -> Self {
        let (tags, devices) = (view.clone(), view.clone());
        let writer = ConfigWriter::new(dir.clone())
            .with_tag_check(Arc::new(move |device| tags.check_device_tags(device)))
            .with_device_check(Arc::new(move |device| devices.check_device_config(device)));
        Self { reader: ConfigReader::new(dir), writer }
    }
}

impl AppState {
    /// Reads the configuration; 503 without a directory.
    pub fn reader(&self) -> Result<&ConfigReader, Problem> {
        self.config.as_ref().map(|c| &c.reader).ok_or_else(no_config)
    }

    /// Changes the configuration; 503 without a directory.
    pub fn writer(&self) -> Result<&ConfigWriter, Problem> {
        self.config.as_ref().map(|c| &c.writer).ok_or_else(no_config)
    }

    pub fn has_config(&self) -> bool {
        self.config.is_some()
    }
}

fn no_config() -> Problem {
    Problem::new(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory")
}

/// What the API needs besides the engine and the accounts. The default is an API without a configuration.
#[derive(Default)]
pub struct ApiOptions {
    /// The directory of the configuration (`None`: its routes answer 503).
    pub config_dir: Option<PathBuf>,
    /// The file of the audit log (`node.yaml` `api.audit_log`); `None`: nothing is recorded.
    pub audit_path: Option<PathBuf>,
    /// The audit log the engine writes to as well. Its hash chain has one head, so everything that writes to the file
    /// uses the same log. `None`: one is made for `audit_path`.
    pub audit_log: Option<Arc<AuditLog>>,
    /// `api.cors_origins`: the origins besides the API's own whose pages may open the live feed.
    pub cors_origins: Vec<String>,
    /// `api.max_import_bytes`: the body cap of the import routes (`None`: 64 MiB).
    pub import_max_bytes: Option<usize>,
    pub live: LiveCfg,
    /// Where refused requests are logged (a test gives it a clock).
    pub refusals: RefusalLog,
    /// The runtime of the engine, when the API has one of its own (D-789): requests that change something run there. `None`: they run
    /// where the API does.
    pub engine: Option<Handle>,
    /// The write pipeline (RFC 0002). `None`: its routes do not exist.
    #[cfg(feature = "writes")]
    pub writes: Option<Arc<WriteService>>,
}

/// The API of `view` for the people of `auth`.
pub fn router(view: Arc<dyn EngineView>, auth: Arc<Auth>, options: ApiOptions) -> Router {
    #[cfg(feature = "writes")]
    if let Some(writes) = options.writes.clone() {
        // what somebody asked for does not wait for an account that is another one by now (RFC 0005 section 6)
        auth.when_an_account_changes(move |name| {
            writes.cancel_of(name, ACCOUNT_CHANGED);
        });
    }
    let app = Arc::new(AppState {
        audit: options.audit_log.unwrap_or_else(|| Arc::new(AuditLog::new(options.audit_path))),
        config: options.config_dir.map(|dir| Config::new(dir, &view)),
        refusals: options.refusals,
        import_max: options.import_max_bytes.unwrap_or(guard::IMPORT_MAX),
        live: LiveHub::new(view.clone(), options.live),
        cors_origins: options.cors_origins,
        identities: Identities::default(),
        jobs: Jobs::default(),
        engine: options.engine,
        #[cfg(feature = "writes")]
        writes: options.writes,
        view,
        auth,
    });
    routes::all(&app)
        // The guard is the one body cap and has read the whole body. The extractors of axum have a cap of their own,
        // 2 MiB, and answered "Failed to buffer the request body" to a KEPServerEX export of 7 MiB that the guard had
        // let through.
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(app.clone(), guard::guard))
        .with_state(app)
}
