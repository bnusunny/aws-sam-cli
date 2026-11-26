//! `samcli/lib/cfn_language_extensions/processors/` (plus `api.py`'s
//! `IntrinsicResolverProcessor`).

pub mod foreach;
pub mod intrinsics;
pub mod parsing;
pub mod policy;

pub use foreach::ForEachProcessor;
pub use intrinsics::IntrinsicResolverProcessor;
pub use parsing::TemplateParsingProcessor;
pub use policy::{ResourcePolicyProcessor, DELETION_POLICY, UPDATE_REPLACE_POLICY};
