//! Flake-input bump cascade DAG orchestrator across Nix repositories.

#![forbid(unsafe_code)]

pub mod auth;
pub mod cli;
pub mod clojure_deps;
pub mod consumers;
pub mod convergence;
pub mod flake_ref;
pub mod forge;
pub mod journal;
pub mod lock;
pub mod orchestrator;
pub mod plan;
pub mod plan_files;
pub mod progress_sidecar;
pub mod resource_gate;
pub mod state_folder;
pub mod step_states;
pub mod steps;
pub mod subject;
pub mod template;
