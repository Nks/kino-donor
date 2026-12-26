#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rule {
    pub scope: Vec<String>,
    pub pattern: String,
    pub anchored: bool,
    pub dir_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KinoIgnore {
    pub skip_all: bool,
    pub rules: Vec<Rule>,
}
