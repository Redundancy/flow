#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Glob(String),
    ReadLines,
    ReadFile,
    Map(String),
    Filter(String),
    Fold { by: Vec<String>, code: String },
    Discover(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    pub stages: Vec<Stage>,
}
