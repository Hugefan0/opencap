//! The API as its clients see it: the router over a fake engine, asked without a socket.
//!
//! There is a file for each file of `src/routes/`, and some that are about all routes: who may ask ([`auth`]), what they
//! may send ([`bodies`]), what the log has of a refusal ([`refusals`]), what is done for a client that has left
//! ([`leaving`]), and whether the contract has every route ([`openapi_drift`]). [`client`] puts the requests; [`engine`]
//! is the engine behind most of them.

mod client;
mod engine;

mod alarms;
mod auth;
mod bodies;
mod browse;
mod channels;
mod config_versions;
mod connections;
mod derived;
mod devices;
mod discover;
mod drivers;
mod health;
mod history;
mod import;
mod jobs;
mod leaving;
mod live;
mod logger;
mod login;
mod node;
mod north;
mod opcua;
mod openapi_drift;
mod project;
mod refusals;
mod roles;
mod setup;
mod stations;
mod stream_copy;
mod streams;
mod tag_groups;
mod tags;
mod ui;
mod ui_strings;
mod users;
#[cfg(not(feature = "writes"))]
mod writes_gate;
