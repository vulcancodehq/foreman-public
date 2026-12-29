//! Pure refinement draft parsing and structural checks, shared by `foremand` and the offline
//! `foreman refine validate-draft`.

pub mod choices;
pub mod coverage;
pub mod draft;
pub mod evidence;
pub mod lane;
mod validate;
pub mod visual;

pub use validate::{
    check_body_choices, extend_unique, gap_finding, leftover_draft, parse_brief_context,
    validate_draft,
};
