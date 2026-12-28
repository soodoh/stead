//! Remote Environments catalog loaded from `environments.toml`.
//!
//! Each configured remote [`Environment`] has a name, its pinned [`Environment::environment_id`],
//! an optional [`Environment::device_id`] (required whenever any Route is a network WebSocket
//! Route), a `notify` flag (default `true`), and an ordered non-empty list of [`Route`]s tried
//! with failover. The local Environment is implicit and never appears in `environments.toml`.
//!
//! Example `environments.toml`:
//!
//! ```toml
//! [environments.docker-host]
//! environment_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
//! device_id = "01KCRT0000DEVC000000000001"
//!
//! [[environments.docker-host.routes]]
//! url = "wss://stead.ts.diloreto.com"
//! proxy = "none"
//!
//! [[environments.docker-host.routes]]
//! ssh = "docker-host"
//! remote_command = "docker exec -i steady steady bridge"
//!
//! [environments.vps]
//! environment_id = "01KCRT0000ENVB000000000002"
//! routes = ["ssh:vps"]
//! ```

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use stead_protocol::Ulid;
use toml_edit::de::Deserializer as TomlDeserializer;

use crate::{SshRoute, WebSocketRoute};

/// The catalog's file name inside the config directory.
const ENVIRONMENTS_FILE_NAME: &str = "environments.toml";

/// Where this install's remote Environments catalog lives, from this process's environment.
///
/// It is `$STEAD_HOME/config/environments.toml` when `STEAD_HOME` is set, otherwise
/// `$XDG_CONFIG_HOME/stead/environments.toml` when `XDG_CONFIG_HOME` is set, otherwise
/// `$HOME/.config/stead/environments.toml`. A variable that is set but empty counts as unset.
pub fn environments_path() -> io::Result<PathBuf> {
    environments_path_from(|name| std::env::var_os(name))
}

fn environments_path_from(var: impl Fn(&str) -> Option<OsString>) -> io::Result<PathBuf> {
    let var = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(stead_home) = var("STEAD_HOME") {
        return Ok(stead_home.join("config").join(ENVIRONMENTS_FILE_NAME));
    }
    if let Some(config_home) = var("XDG_CONFIG_HOME") {
        return Ok(config_home.join("stead").join(ENVIRONMENTS_FILE_NAME));
    }
    if let Some(home) = var("HOME") {
        return Ok(home
            .join(".config")
            .join("stead")
            .join(ENVIRONMENTS_FILE_NAME));
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        "neither XDG_CONFIG_HOME nor HOME is set",
    ))
}

/// One way to reach a remote Environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// Over SSH, running `steady bridge` or a custom remote command.
    Ssh(SshRoute),
    /// Over a WebSocket, directly or through an HTTP CONNECT proxy.
    WebSocket(WebSocketRoute),
}

impl Route {
    /// A short human-readable label for this Route (never includes a proxy URL).
    pub fn label(&self) -> String {
        match self {
            Self::Ssh(route) => {
                if route.dest().starts_with("ssh://") {
                    route.dest().to_owned()
                } else {
                    format!("ssh:{}", route.dest())
                }
            }
            Self::WebSocket(route) => route.url().to_owned(),
        }
    }

    pub(crate) fn validate_config(&self) -> Result<(), String> {
        match self {
            Self::Ssh(route) => {
                validate_ssh_dest(route.dest())?;
                if route.remote_command().trim().is_empty() {
                    return Err("SSH `remote_command` cannot be empty".to_owned());
                }
                Ok(())
            }
            Self::WebSocket(route) => route.validate_config(),
        }
    }
}

/// One remote Environment configured in `environments.toml`.
///
/// The local Environment is implicit and never appears in `environments.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    /// Its name, as written in `environments.toml` (never `"local"`).
    pub name: String,
    /// Its pinned Environment id. Any Route whose `server_hello` carries a different id is
    /// rejected before `hello` is sent.
    pub environment_id: Ulid,
    /// This Device's id on this Environment, for authenticating network Routes. Required when
    /// any Route is a [`Route::WebSocket`]; optional for SSH-only Environments.
    pub device_id: Option<Ulid>,
    /// Whether the local Steady subscribes to this Environment for remote notifications.
    /// Defaults to `true`.
    pub notify: bool,
    /// Ordered list of Routes tried with failover.
    pub routes: Vec<Route>,
}

/// The remote Environments loaded from `environments.toml`, in file order.
///
/// The local Environment is implicit and never appears in this catalog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Environments {
    environments: Vec<Environment>,
}

impl Environments {
    /// Loads `environments.toml` from `path`.
    ///
    /// A missing file returns an empty catalog, because the local Environment is implicit.
    pub fn load(path: &Path) -> Result<Self, EnvironmentsError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(EnvironmentsError::Io(error)),
        };
        text.parse()
    }

    /// Loads `environments.toml` from [`environments_path`].
    ///
    /// A missing file returns an empty catalog.
    pub fn load_from_env() -> Result<Self, EnvironmentsError> {
        let path = environments_path().map_err(EnvironmentsError::Io)?;
        Self::load(&path)
    }

    /// Returns the configured Environment named `name`, or `None` if absent.
    pub fn get(&self, name: &str) -> Option<&Environment> {
        self.environments.iter().find(|env| env.name == name)
    }

    /// Iterates over all configured remote Environments in file order.
    pub fn iter(&self) -> std::slice::Iter<'_, Environment> {
        self.environments.iter()
    }

    /// Returns the configured remote Environments as a slice, in file order.
    pub fn as_slice(&self) -> &[Environment] {
        &self.environments
    }

    /// The number of configured remote Environments.
    pub fn len(&self) -> usize {
        self.environments.len()
    }

    /// Whether no remote Environments are configured.
    pub fn is_empty(&self) -> bool {
        self.environments.is_empty()
    }
}

impl IntoIterator for Environments {
    type Item = Environment;
    type IntoIter = std::vec::IntoIter<Environment>;

    fn into_iter(self) -> Self::IntoIter {
        self.environments.into_iter()
    }
}

impl<'a> IntoIterator for &'a Environments {
    type Item = &'a Environment;
    type IntoIter = std::slice::Iter<'a, Environment>;

    fn into_iter(self) -> Self::IntoIter {
        self.environments.iter()
    }
}

impl FromStr for Environments {
    type Err = EnvironmentsError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let deserializer =
            TomlDeserializer::parse(text).map_err(|error| EnvironmentsError::parse(text, error))?;
        let raw = RawFile::deserialize(deserializer)
            .map_err(|error| EnvironmentsError::parse(text, error))?;
        let mut environments = Vec::with_capacity(raw.environments.len());
        for (name, entry) in raw.environments {
            environments.push(validate_environment(name, entry)?);
        }
        Ok(Self { environments })
    }
}

/// Why [`Client::connect_environment`](crate::Client::connect_environment) couldn't start
/// connecting to an [`Environment`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvironmentConnectError {
    /// The Environment has no Routes.
    NoRoutes,
    /// A network (WebSocket) Route requires [`Environment::device_id`], which is missing.
    MissingDeviceId,
    /// A network (WebSocket) Route requires a [`DeviceSigner`](crate::DeviceSigner), which wasn't
    /// provided.
    MissingDeviceSigner,
    /// One of the Environment's Routes failed config validation.
    InvalidRoute(String),
}

impl fmt::Display for EnvironmentConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRoutes => f.write_str("Environment must have at least one Route"),
            Self::MissingDeviceId => f.write_str("network (WebSocket) Routes require `device_id`"),
            Self::MissingDeviceSigner => {
                f.write_str("network (WebSocket) Routes require a Device key signer")
            }
            Self::InvalidRoute(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for EnvironmentConnectError {}

/// Why `environments.toml` couldn't be loaded or wasn't valid.
///
/// Error messages never repeat a WebSocket Route's `proxy` URL, which can hold a password.
#[derive(Debug)]
pub enum EnvironmentsError {
    /// The file couldn't be read, or no config directory could be resolved.
    Io(io::Error),
    /// The file isn't valid TOML or violates the `environments.toml` schema.
    Parse {
        /// The 1-based line where the error occurred, if known.
        line: Option<usize>,
        /// What is wrong, without quoting raw source lines.
        message: String,
    },
    /// An Environment or Route entry failed validation.
    Invalid {
        /// The Environment name, when the error belongs to a single entry.
        environment: Option<String>,
        /// What is wrong, without repeating any `proxy` URL.
        message: String,
    },
}

impl EnvironmentsError {
    fn parse(text: &str, error: toml_edit::de::Error) -> Self {
        let line = error
            .span()
            .map(|span| text[..span.start].matches('\n').count() + 1);
        // `error.message()` never quotes raw source lines, so a `proxy` password on the same or an
        // adjacent line cannot leak into the error text.
        Self::Parse {
            line,
            message: error.message().to_owned(),
        }
    }

    fn invalid(environment: impl Into<Option<String>>, message: impl Into<String>) -> Self {
        Self::Invalid {
            environment: environment.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for EnvironmentsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "couldn't read environments.toml: {error}"),
            Self::Parse {
                line: Some(line),
                message,
            } => write!(f, "environments.toml line {line}: {message}"),
            Self::Parse {
                line: None,
                message,
            } => write!(f, "environments.toml: {message}"),
            Self::Invalid {
                environment: Some(name),
                message,
            } => write!(f, "environment `{name}`: {message}"),
            Self::Invalid {
                environment: None,
                message,
            } => f.write_str(message),
        }
    }
}

impl std::error::Error for EnvironmentsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Parse { .. } | Self::Invalid { .. } => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default, deserialize_with = "ordered_environments")]
    environments: Vec<(String, RawEnvironment)>,
}

fn ordered_environments<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(String, RawEnvironment)>, D::Error> {
    struct OrderedMap;

    impl<'de> Visitor<'de> for OrderedMap {
        type Value = Vec<(String, RawEnvironment)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a table of Environments")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = Vec::new();
            while let Some((name, env)) = map.next_entry()? {
                entries.push((name, env));
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_map(OrderedMap)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEnvironment {
    environment_id: Ulid,
    #[serde(default)]
    device_id: Option<Ulid>,
    #[serde(default = "default_notify")]
    notify: bool,
    routes: Vec<RawRoute>,
}

fn default_notify() -> bool {
    true
}

enum RawRoute {
    Shorthand(String),
    Table(RawRouteTable),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRouteTable {
    #[serde(default)]
    ssh: Option<String>,
    #[serde(default)]
    remote_command: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    proxy: Option<String>,
}

impl<'de> Deserialize<'de> for RawRoute {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RouteVisitor;

        impl<'de> Visitor<'de> for RouteVisitor {
            type Value = RawRoute;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Route string (`wss://...`, `ws://...`, `ssh:...`) or table")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RawRoute::Shorthand(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(RawRoute::Shorthand(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RawRouteTable::deserialize(MapAccessDeserializer::new(map)).map(RawRoute::Table)
            }
        }

        deserializer.deserialize_any(RouteVisitor)
    }
}

fn validate_environment(
    name: String,
    raw: RawEnvironment,
) -> Result<Environment, EnvironmentsError> {
    if name.trim().is_empty() {
        return Err(EnvironmentsError::invalid(
            None,
            "Environment name cannot be empty",
        ));
    }
    if name != name.trim() || name.chars().any(char::is_control) {
        return Err(EnvironmentsError::invalid(
            Some(name),
            "Environment name cannot have leading/trailing whitespace or control characters",
        ));
    }
    if name.eq_ignore_ascii_case("local") {
        return Err(EnvironmentsError::invalid(
            Some(name),
            "`local` is reserved for the implicit local Environment",
        ));
    }
    if raw.routes.is_empty() {
        return Err(EnvironmentsError::invalid(
            Some(name),
            "must list at least one Route",
        ));
    }

    let mut routes = Vec::with_capacity(raw.routes.len());
    let mut has_websocket = false;
    for (index, raw_route) in raw.routes.into_iter().enumerate() {
        let route = validate_route(raw_route).map_err(|why| {
            EnvironmentsError::invalid(Some(name.clone()), format!("route {}: {why}", index + 1))
        })?;
        if matches!(route, Route::WebSocket(_)) {
            has_websocket = true;
        }
        routes.push(route);
    }

    if has_websocket && raw.device_id.is_none() {
        return Err(EnvironmentsError::invalid(
            Some(name),
            "network (WebSocket) Routes require `device_id`",
        ));
    }

    Ok(Environment {
        name,
        environment_id: raw.environment_id,
        device_id: raw.device_id,
        notify: raw.notify,
        routes,
    })
}

fn validate_route(raw: RawRoute) -> Result<Route, String> {
    let route = match raw {
        RawRoute::Shorthand(text) => parse_shorthand_route(&text)?,
        RawRoute::Table(table) => parse_table_route(table)?,
    };
    route.validate_config()?;
    Ok(route)
}

fn parse_shorthand_route(text: &str) -> Result<Route, String> {
    if text.starts_with("wss://") || text.starts_with("ws://") {
        return Ok(Route::WebSocket(WebSocketRoute::new(text)));
    }
    if text.starts_with("ssh://") {
        validate_ssh_dest(text)?;
        return Ok(Route::Ssh(SshRoute::new(text)));
    }
    if let Some(dest) = text.strip_prefix("ssh:") {
        validate_ssh_dest(dest)?;
        return Ok(Route::Ssh(SshRoute::new(dest)));
    }
    Err(format!(
        "`{text}` isn't a `wss://`, `ws://`, or `ssh:` Route"
    ))
}

fn parse_table_route(table: RawRouteTable) -> Result<Route, String> {
    match (table.ssh, table.url) {
        (Some(_), Some(_)) => Err("a Route cannot set both `ssh` and `url`".to_owned()),
        (None, None) => Err("a Route must set either `ssh` or `url`".to_owned()),
        (Some(dest), None) => {
            if table.proxy.is_some() {
                return Err("an SSH Route cannot set `proxy`".to_owned());
            }
            validate_ssh_dest(&dest)?;
            let mut route = SshRoute::new(dest);
            if let Some(remote_command) = table.remote_command {
                if remote_command.trim().is_empty() {
                    return Err("SSH `remote_command` cannot be empty".to_owned());
                }
                route = route.with_remote_command(remote_command);
            }
            Ok(Route::Ssh(route))
        }
        (None, Some(url)) => {
            if table.remote_command.is_some() {
                return Err("a WebSocket Route cannot set `remote_command`".to_owned());
            }
            let mut route = WebSocketRoute::new(url);
            if let Some(proxy) = table.proxy {
                route = route.with_proxy(proxy);
            }
            Ok(Route::WebSocket(route))
        }
    }
}

fn validate_ssh_dest(dest: &str) -> Result<(), String> {
    let target = dest.strip_prefix("ssh://").unwrap_or(dest);
    if target.trim().is_empty() {
        return Err("SSH destination cannot be empty".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn resolve(vars: &[(&str, &str)]) -> io::Result<PathBuf> {
        let vars: HashMap<String, OsString> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        environments_path_from(|name| vars.get(name).cloned())
    }

    #[test]
    fn it_is_under_xdg_config_home() {
        assert_eq!(
            resolve(&[("XDG_CONFIG_HOME", "/cfg"), ("HOME", "/home/me")]).unwrap(),
            PathBuf::from("/cfg/stead/environments.toml")
        );
    }

    #[test]
    fn without_xdg_config_home_it_falls_back_to_home() {
        assert_eq!(
            resolve(&[("HOME", "/Users/me")]).unwrap(),
            PathBuf::from("/Users/me/.config/stead/environments.toml")
        );
    }

    #[test]
    fn stead_home_overrides_xdg_and_home() {
        assert_eq!(
            resolve(&[
                ("STEAD_HOME", "/home/me/.stead-dev"),
                ("XDG_CONFIG_HOME", "/cfg"),
                ("HOME", "/home/me"),
            ])
            .unwrap(),
            PathBuf::from("/home/me/.stead-dev/config/environments.toml")
        );
    }

    #[test]
    fn empty_variables_count_as_unset() {
        assert_eq!(
            resolve(&[
                ("STEAD_HOME", ""),
                ("XDG_CONFIG_HOME", ""),
                ("HOME", "/home/me"),
            ])
            .unwrap(),
            PathBuf::from("/home/me/.config/stead/environments.toml")
        );
    }

    #[test]
    fn missing_all_variables_fails_with_not_found() {
        let err = resolve(&[]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }
}
