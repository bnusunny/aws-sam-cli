//! `samcli/lib/cfn_language_extensions/pipeline.py`.

use serde_json::{Map, Value};

use crate::error::Result;
use crate::models::TemplateProcessingContext;

/// `TemplateProcessor`: transforms or validates the context in place.
pub trait TemplateProcessor {
    fn process_template(&self, ctx: &mut TemplateProcessingContext) -> Result<()>;
}

/// `ProcessingPipeline`: runs processors in order and stops at the first error.
#[derive(Default)]
pub struct ProcessingPipeline {
    processors: Vec<Box<dyn TemplateProcessor>>,
}

impl ProcessingPipeline {
    pub fn new(processors: Vec<Box<dyn TemplateProcessor>>) -> Self {
        ProcessingPipeline { processors }
    }

    pub fn len(&self) -> usize {
        self.processors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.processors.is_empty()
    }

    /// `process_template`: the processed fragment.
    pub fn process_template(
        &self,
        ctx: &mut TemplateProcessingContext,
    ) -> Result<Map<String, Value>> {
        for p in &self.processors {
            p.process_template(ctx)?;
        }
        Ok(ctx.fragment.clone())
    }
}
