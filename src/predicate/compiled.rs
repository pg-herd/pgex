use std::ops::Range;

use super::parameters::parsing::ParameterValue;

#[derive(Clone, Eq, PartialEq)]
pub struct Predicate {
    pub sql: String,
    /// Entries are in PostgreSQL bind-index order.
    pub parameters: Vec<BoundParameter>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct BoundParameter {
    pub bind_span: Range<usize>,
    pub value: ParameterValue,
}
