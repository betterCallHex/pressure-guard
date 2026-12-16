use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;

#[derive(Debug, Default, PartialEq)]
pub struct Shape {
    pub each: Option<Path>,
    pub filters: Vec<Filter>,
    pub format: Format,
    pub sort: Option<Sort>,
    pub limit: Option<usize>,
    pub stats: Vec<Path>,
    pub group: Option<Group>,
}

#[derive(Debug, Default, PartialEq)]
pub enum Format {
    #[default]
    Json,
    Brief,
    Table(Vec<Path>),
}

impl Shape {
    pub fn choose(&mut self, format: Format) -> Result<(), String> {
        if self.format != Format::Json {
            return Err("--brief and --fields are two ways to print a line: pick one".to_string());
        }
        self.format = format;
        Ok(())
    }

    pub fn check(&self, follow: bool) -> Result<(), String> {
        if self.aggregates() && (self.format != Format::Json || self.sort.is_some()) {
            return Err("--stats and --group-by print their own table, so they take no --brief, --fields or --sort".to_string());
        }
        if follow && (self.aggregates() || self.sort.is_some() || self.limit.is_some()) {
            return Err("--follow prints lines as they are written, so it takes no --sort, --limit, --stats or --group-by".to_string());
        }
        Ok(())
    }

    fn aggregates(&self) -> bool {
        !self.stats.is_empty() || self.group.is_some()
    }

    fn paths(&self) -> Vec<Path> {
        let fields = match &self.format {
            Format::Table(fields) => fields.as_slice(),
            _ => &[],
        };
        self.each
            .iter()
            .chain(self.filters.iter().flat_map(|filter| filter.any.iter().map(|condition| &condition.path)))
            .chain(fields)
            .chain(self.sort.iter().map(|sort| &sort.path))
            .chain(&self.stats)
            .chain(self.group.iter().map(|group| &group.path))
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    name: String,
    pointer: String,
}

impl Path {
    pub fn parse(text: &str) -> Result<Path, String> {
        let segment = |segment: &str| !segment.is_empty() && segment.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if text.split('.').all(segment) {
            Ok(Path { name: text.to_string(), pointer: format!("/{}", text.replace('.', "/")) })
        } else {
            Err(format!("`{text}` is not a field such as memory.free_percent or jobs.0.name"))
        }
    }

    pub fn list(text: &str) -> Result<Vec<Path>, String> {
        text.split(',').map(|path| Path::parse(path.trim())).collect()
    }

    fn find<'a>(&self, entry: &'a Value) -> Option<&'a Value> {
        entry.pointer(&self.pointer)
    }

    fn each(&self, entry: &Value) -> Vec<Value> {
        let Some(Value::Array(items)) = self.find(entry) else {
            return Vec::new();
        };
        let row = |item: &Value| {
            let mut row = entry.clone();
            if let Some(slot) = row.pointer_mut(&self.pointer) {
                *slot = item.clone();
            }
            row
        };
        items.iter().map(row).collect()
    }

    fn cell(&self, entry: &Value) -> String {
        match self.find(entry) {
            Some(Value::String(time)) if self.name == "time" && time.len() >= 19 => time[..19].replacen('T', " ", 1),
            Some(value) => cell(value),
            None => String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Contains,
}

const COMPARISONS: [(&str, Comparison); 7] = [
    (">=", Comparison::GreaterOrEqual),
    ("<=", Comparison::LessOrEqual),
    ("!=", Comparison::NotEqual),
    ("=", Comparison::Equal),
    (">", Comparison::Greater),
    ("<", Comparison::Less),
    ("~", Comparison::Contains),
];

#[derive(Debug, PartialEq)]
pub struct Filter {
    any: Vec<Condition>,
}

impl Filter {
    pub fn parse(text: &str) -> Result<Filter, String> {
        Ok(Filter { any: text.split(" or ").map(Condition::parse).collect::<Result<_, _>>()? })
    }

    fn keeps(&self, entry: &Value) -> bool {
        self.any.iter().any(|condition| condition.keeps(entry))
    }
}

#[derive(Debug, PartialEq)]
struct Condition {
    path: Path,
    comparison: Comparison,
    operand: String,
}

impl Condition {
    fn parse(text: &str) -> Result<Condition, String> {
        let malformed = || format!("`{text}` is not a condition such as scan_ms>100, memory.pressure!=normal or message~chrome");
        let start = text.find(['=', '!', '<', '>', '~']).ok_or_else(malformed)?;
        let (path, rest) = text.split_at(start);
        let (symbol, comparison) = COMPARISONS.iter().find(|(symbol, _)| rest.starts_with(symbol)).ok_or_else(malformed)?;
        Ok(Condition { path: Path::parse(path.trim())?, comparison: *comparison, operand: rest[symbol.len()..].trim().to_string() })
    }

    fn keeps(&self, entry: &Value) -> bool {
        let value = self.path.find(entry).unwrap_or(&Value::Null);
        let ordered = |accept: fn(Ordering) -> bool| order(value, &self.operand).is_some_and(accept);
        match self.comparison {
            Comparison::Equal => equal(value, &self.operand),
            Comparison::NotEqual => !equal(value, &self.operand),
            Comparison::Less => ordered(Ordering::is_lt),
            Comparison::LessOrEqual => ordered(Ordering::is_le),
            Comparison::Greater => ordered(Ordering::is_gt),
            Comparison::GreaterOrEqual => ordered(Ordering::is_ge),
            Comparison::Contains => !value.is_null() && cell(value).to_lowercase().contains(&self.operand.to_lowercase()),
        }
    }
}

fn equal(value: &Value, operand: &str) -> bool {
    order(value, operand) == Some(Ordering::Equal) || serde_json::from_str::<Value>(operand).is_ok_and(|operand| operand == *value)
}

fn order(value: &Value, operand: &str) -> Option<Ordering> {
    match (number(value), operand.parse::<f64>(), value) {
        (Some(number), Ok(operand), _) => number.partial_cmp(&operand),
        (None, Err(_), Value::String(text)) => Some(text.as_str().cmp(operand)),
        _ => None,
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Array(items) => Some(items.len() as f64),
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
pub struct Sort {
    path: Path,
    descending: bool,
}

impl Sort {
    pub fn parse(text: &str) -> Result<Sort, String> {
        let descending = text.starts_with('-');
        Ok(Sort { path: Path::parse(text.trim_start_matches('-'))?, descending })
    }

    fn order(&self, a: &Option<Key>, b: &Option<Key>) -> Ordering {
        match (a, b) {
            (Some(a), Some(b)) if self.descending => b.cmp(a),
            (Some(a), Some(b)) => a.cmp(b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Group {
    path: Path,
    width: Option<f64>,
}

impl Group {
    pub fn parse(text: &str) -> Result<Group, String> {
        let Some((path, width)) = text.split_once(':') else {
            return Ok(Group { path: Path::parse(text)?, width: None });
        };
        let width = width.parse::<f64>().ok().filter(|width| *width > 0.0);
        let width = width.ok_or_else(|| format!("`{text}` needs a bucket width above 0 after the colon, such as {path}:200"))?;
        Ok(Group { path: Path::parse(path)?, width: Some(width) })
    }

    fn key(&self, entry: &Value) -> Key {
        let value = self.path.find(entry);
        match (self.width, value.and_then(number)) {
            (Some(width), Some(number)) => Key::Number((number / width).floor() * width),
            _ => value.and_then(key).unwrap_or_else(|| Key::Text("null".to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Key {
    Number(f64),
    Text(String),
}

impl Eq for Key {}

impl Ord for Key {
    fn cmp(&self, other: &Key) -> Ordering {
        match (self, other) {
            (Key::Number(a), Key::Number(b)) => a.total_cmp(b),
            (Key::Number(_), Key::Text(_)) => Ordering::Less,
            (Key::Text(_), Key::Number(_)) => Ordering::Greater,
            (Key::Text(a), Key::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Key) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Key::Number(number) => formatter.write_str(&decimal(*number)),
            Key::Text(text) => formatter.write_str(text),
        }
    }
}

fn key(value: &Value) -> Option<Key> {
    match (number(value), value) {
        (Some(number), _) => Some(Key::Number(number)),
        (None, Value::Null) => None,
        (None, other) => Some(Key::Text(cell(other))),
    }
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.replace(['\t', '\n'], " "),
        Value::Number(number) if number.is_f64() => number.as_f64().map(decimal).unwrap_or_default(),
        other => other.to_string(),
    }
}

fn decimal(number: f64) -> String {
    let fixed = format!("{number:.3}");
    fixed.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub struct Unresolved {
    pub fields: Vec<String>,
    pub known: Vec<String>,
}

pub struct Reader<'a, W: Write> {
    shape: &'a Shape,
    paths: Vec<Path>,
    out: W,
    shown: usize,
    sorted: Vec<(Option<Key>, String)>,
    tallies: BTreeMap<Key, Tally>,
    coverage: Coverage,
}

impl<'a, W: Write> Reader<'a, W> {
    pub fn new(shape: &'a Shape, mut out: W) -> std::io::Result<Reader<'a, W>> {
        if let Format::Table(fields) = &shape.format {
            writeln!(out, "{}", fields.iter().map(|field| field.name.as_str()).collect::<Vec<_>>().join("\t"))?;
        }
        let paths = shape.paths();
        Ok(Reader { shape, paths, out, shown: 0, sorted: Vec::new(), tallies: BTreeMap::new(), coverage: Coverage::default() })
    }

    pub fn take(&mut self, line: &str) -> bool {
        if self.paths.is_empty() {
            return self.show(line, &Value::Null);
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return true;
        };
        self.coverage.observe(&entry, &self.paths, "whole");
        let Some(each) = &self.shape.each else {
            return self.keep(line, &entry);
        };
        for row in each.each(&entry) {
            self.coverage.observe(&row, &self.paths, "each");
            if !self.keep(&row.to_string(), &row) {
                return false;
            }
        }
        true
    }

    fn keep(&mut self, line: &str, entry: &Value) -> bool {
        if !self.shape.filters.iter().all(|filter| filter.keeps(entry)) {
            return true;
        }
        if self.shape.aggregates() {
            self.tally(entry);
            return true;
        }
        match &self.shape.sort {
            Some(sort) => {
                self.sorted.push((sort.path.find(entry).and_then(key), line.to_string()));
                true
            }
            None => self.show(line, entry),
        }
    }

    pub fn flush(&mut self) -> bool {
        self.out.flush().is_ok()
    }

    pub fn finish(mut self) -> std::io::Result<Unresolved> {
        if let Some(sort) = &self.shape.sort {
            let mut sorted = std::mem::take(&mut self.sorted);
            sorted.sort_by(|a, b| sort.order(&a.0, &b.0));
            for (_, line) in sorted {
                let entry = serde_json::from_str(&line).unwrap_or_default();
                if !self.show(&line, &entry) {
                    break;
                }
            }
        }
        if self.shape.aggregates() {
            self.write_tallies()?;
        }
        self.out.flush()?;
        Ok(self.coverage.unresolved(&self.paths))
    }

    fn show(&mut self, line: &str, entry: &Value) -> bool {
        let text = match &self.shape.format {
            Format::Json => Some(line.to_string()),
            Format::Brief => crate::review::brief(line),
            Format::Table(fields) => Some(fields.iter().map(|field| field.cell(entry)).collect::<Vec<_>>().join("\t")),
        };
        let Some(text) = text else {
            return true;
        };
        if writeln!(self.out, "{text}").is_err() {
            return false;
        }
        self.shown += 1;
        self.shape.limit.is_none_or(|limit| self.shown < limit)
    }

    fn tally(&mut self, entry: &Value) {
        let key = self.shape.group.as_ref().map_or(Key::Text(String::new()), |group| group.key(entry));
        let tally = self.tallies.entry(key).or_default();
        tally.lines += 1;
        tally.values.resize_with(self.shape.stats.len(), Vec::new);
        for (values, path) in tally.values.iter_mut().zip(&self.shape.stats) {
            values.extend(path.find(entry).and_then(number));
        }
    }

    fn write_tallies(&mut self) -> std::io::Result<()> {
        let mut tallies: Vec<(&Key, &mut Tally)> = self.tallies.iter_mut().collect();
        if self.shape.group.as_ref().is_some_and(|group| group.width.is_none()) {
            tallies.sort_by(|a, b| b.1.lines.cmp(&a.1.lines).then_with(|| a.0.cmp(b.0)));
        }
        let group = self.shape.group.as_ref().map(|group| format!("{}\t", group.path.name)).unwrap_or_default();
        let header = if self.shape.stats.is_empty() { "lines" } else { "field\tn\tmin\tmean\tp50\tp95\tmax" };
        writeln!(self.out, "{group}{header}")?;
        let grouped = self.shape.group.is_some();
        for (key, tally) in tallies.into_iter().take(self.shape.limit.unwrap_or(usize::MAX)) {
            let key = if grouped { format!("{key}\t") } else { String::new() };
            if self.shape.stats.is_empty() {
                writeln!(self.out, "{key}{}", tally.lines)?;
            }
            for (path, values) in self.shape.stats.iter().zip(&mut tally.values) {
                writeln!(self.out, "{key}{}\t{}", path.name, spread(values))?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Tally {
    lines: usize,
    values: Vec<Vec<f64>>,
}

fn spread(values: &mut [f64]) -> String {
    if values.is_empty() {
        return "0\t\t\t\t\t".to_string();
    }
    values.sort_by(f64::total_cmp);
    let rank = |share: f64| values[((share * values.len() as f64).ceil() as usize).clamp(1, values.len()) - 1];
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let columns = [values[0], mean, rank(0.5), rank(0.95), values[values.len() - 1]];
    format!("{}\t{}", values.len(), columns.map(decimal).join("\t"))
}

#[derive(Default)]
struct Coverage {
    resolved: HashSet<String>,
    known: BTreeSet<String>,
    described: HashSet<String>,
}

impl Coverage {
    fn observe(&mut self, entry: &Value, paths: &[Path], shape: &str) {
        for path in paths {
            if !self.resolved.contains(&path.name) && path.find(entry).is_some() {
                self.resolved.insert(path.name.clone());
            }
        }
        let kind = format!("{} {shape}", entry["event"].as_str().unwrap_or_default());
        if !self.described.contains(&kind) {
            self.described.insert(kind);
            leaves(entry, "", &mut self.known);
        }
    }

    fn unresolved(self, paths: &[Path]) -> Unresolved {
        let mut fields: Vec<String> = paths.iter().map(|path| path.name.clone()).filter(|path| !self.resolved.contains(path)).collect();
        fields.sort();
        fields.dedup();
        if self.described.is_empty() {
            fields.clear();
        }
        Unresolved { fields, known: self.known.into_iter().collect() }
    }
}

fn leaves(value: &Value, prefix: &str, known: &mut BTreeSet<String>) {
    if !prefix.is_empty() {
        known.insert(prefix.to_string());
    }
    let Value::Object(fields) = value else {
        return;
    };
    for (name, value) in fields {
        let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}.{name}") };
        leaves(value, &path, known);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"time":"2026-12-15T14:05:10.000+01:00","event":"sample","scan_ms":12.5,"memory":{"free_percent":28,"pressure":"elevated"},"agent_work":{"waiting_their_turn":[311,312]},"busiest_processes":[{"name":"node","cpu_percent":180}]}"#;

    fn entry(line: &str) -> Value {
        serde_json::from_str(line).unwrap()
    }

    fn keeps(condition: &str) -> bool {
        Filter::parse(condition).unwrap().keeps(&entry(SAMPLE))
    }

    #[test]
    fn a_condition_compares_numbers_as_numbers_and_text_as_text() {
        assert!(keeps("scan_ms>12"));
        assert!(!keeps("scan_ms>=13"));
        assert!(keeps("memory.free_percent<=28"));
        assert!(keeps("memory.pressure=elevated"));
        assert!(keeps("memory.pressure!=normal"));
        assert!(keeps("time>=2026-12-15T14:05"));
        assert!(!keeps("memory.pressure>5"));
    }

    #[test]
    fn a_missing_field_equals_null_and_passes_no_ordering() {
        assert!(keeps("memory.thrashing!=true"));
        assert!(keeps("memory.thrashing=null"));
        assert!(!keeps("memory.thrashing>0"));
        assert!(!keeps("memory.thrashing~e"));
    }

    #[test]
    fn an_array_compares_as_its_length_or_its_json_and_contains_matches_its_text() {
        assert!(keeps("agent_work.waiting_their_turn>1"));
        assert!(keeps("agent_work.waiting_their_turn!=[]"));
        assert!(keeps("agent_work.waiting_their_turn~312"));
        assert!(keeps("busiest_processes~NODE"));
        assert!(keeps("busiest_processes.0.cpu_percent>100"));
    }

    #[test]
    fn a_cell_prints_a_number_without_trailing_zeros() {
        assert_eq!(cell(&serde_json::json!(13330.0)), "13330");
        assert_eq!(cell(&serde_json::json!(5.25)), "5.25");
        assert_eq!(cell(&serde_json::json!(98765)), "98765");
    }

    #[test]
    fn a_malformed_condition_or_field_is_refused() {
        assert!(Filter::parse("scan_ms").is_err());
        assert!(Filter::parse("scan ms>3").is_err());
        assert!(Path::list("memory..free").is_err());
        assert!(Group::parse("scan_ms:0").is_err());
    }

    fn run(shape: &Shape, lines: &[&str]) -> (String, Unresolved) {
        let mut out = Vec::new();
        let mut reader = Reader::new(shape, &mut out).unwrap();
        for line in lines {
            if !reader.take(line) {
                break;
            }
        }
        let unresolved = reader.finish().unwrap();
        (String::from_utf8(out).unwrap(), unresolved)
    }

    fn scan(minute: u32, scan_ms: f64) -> String {
        format!(r#"{{"time":"2026-12-15T14:{minute:02}:00.000+01:00","event":"sample","scan_ms":{scan_ms},"memory":{{"free_percent":{}}}}}"#, 50 + minute)
    }

    #[test]
    fn fields_print_one_tab_separated_row_per_kept_line_under_a_header() {
        let shape = Shape {
            filters: vec![Filter::parse("scan_ms>10").unwrap()],
            format: Format::Table(Path::list("time,scan_ms,memory.free_percent,memory.pressure").unwrap()),
            ..Shape::default()
        };
        let lines = [scan(1, 5.0), scan(2, 40.0), scan(3, 12.5)];
        let (out, _) = run(&shape, &lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            out,
            "time\tscan_ms\tmemory.free_percent\tmemory.pressure\n2026-12-15 14:02:00\t40\t52\t\n2026-12-15 14:03:00\t12.5\t53\t\n"
        );
    }

    #[test]
    fn conditions_joined_by_or_keep_a_line_any_of_them_keeps() {
        let either = Shape { filters: vec![Filter::parse("scan_ms>30 or memory.free_percent<52").unwrap()], ..Shape::default() };
        let lines = [scan(1, 5.0), scan(2, 6.0), scan(3, 40.0)];
        let (out, _) = run(&either, &lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(out, format!("{}\n{}\n", lines[0], lines[2]));
    }

    #[test]
    fn each_turns_every_element_of_an_array_into_its_own_row() {
        let ended = r#"{"time":"2026-12-15T15:14:05.000+01:00","event":"turns_ended","jobs":[{"name":"tsc","held_seconds":25},{"name":"node","held_seconds":97},{"name":"jest","held_seconds":0}]}"#;
        let started = r#"{"time":"2026-12-15T15:10:00.000+01:00","event":"started"}"#;
        let shape = Shape {
            each: Some(Path::parse("jobs").unwrap()),
            filters: vec![Filter::parse("jobs.held_seconds>0").unwrap()],
            format: Format::Table(Path::list("time,jobs.name,jobs.held_seconds").unwrap()),
            sort: Some(Sort::parse("-jobs.held_seconds").unwrap()),
            ..Shape::default()
        };
        let (out, _) = run(&shape, &[started, ended]);
        assert_eq!(out, "time\tjobs.name\tjobs.held_seconds\n2026-12-15 15:14:05\tnode\t97\n2026-12-15 15:14:05\ttsc\t25\n");
        let typo = Shape { each: Some(Path::parse("jobs").unwrap()), format: Format::Table(Path::list("jobs.nam").unwrap()), ..Shape::default() };
        let (_, unresolved) = run(&typo, &[ended]);
        assert_eq!(unresolved.fields, ["jobs.nam"]);
        assert!(unresolved.known.contains(&"jobs.name".to_string()));
    }

    #[test]
    fn a_sort_orders_lines_with_missing_values_last_and_a_limit_keeps_the_first() {
        let started = r#"{"time":"2026-12-15T14:00:00.000+01:00","event":"started"}"#;
        let lines = [scan(1, 5.0), started.to_string(), scan(2, 40.0), scan(3, 12.5)];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let sorted = |sort: &str, limit| Shape {
            format: Format::Table(Path::list("scan_ms").unwrap()),
            sort: Some(Sort::parse(sort).unwrap()),
            limit,
            ..Shape::default()
        };
        assert_eq!(run(&sorted("-scan_ms", Some(2)), &lines).0, "scan_ms\n40\n12.5\n");
        assert_eq!(run(&sorted("scan_ms", None), &lines).0, "scan_ms\n5\n12.5\n40\n\n");
    }

    #[test]
    fn a_limit_without_a_sort_stops_at_the_first_lines_in_time_order() {
        let shape = Shape { limit: Some(1), ..Shape::default() };
        let lines = [scan(1, 5.0), scan(2, 40.0)];
        assert_eq!(run(&shape, &[&lines[0], &lines[1]]).0, format!("{}\n", lines[0]));
    }

    #[test]
    fn group_by_counts_lines_per_value_most_first() {
        let shape = Shape { group: Some(Group::parse("event").unwrap()), ..Shape::default() };
        let started = r#"{"time":"2026-12-15T14:00:00.000+01:00","event":"started"}"#;
        let lines = [scan(1, 5.0), started.to_string(), scan(2, 40.0)];
        let (out, _) = run(&shape, &lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(out, "event\tlines\nsample\t2\nstarted\t1\n");
    }

    #[test]
    fn stats_give_count_min_mean_median_95th_and_max_per_bucket_in_bucket_order() {
        let shape = Shape {
            stats: vec![Path::parse("scan_ms").unwrap()],
            group: Some(Group::parse("memory.free_percent:2").unwrap()),
            ..Shape::default()
        };
        let lines = [scan(1, 10.0), scan(2, 20.0), scan(3, 30.0), scan(0, 1.0)];
        let (out, _) = run(&shape, &lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            out,
            "memory.free_percent\tfield\tn\tmin\tmean\tp50\tp95\tmax\n50\tscan_ms\t2\t1\t5.5\t1\t10\t10\n52\tscan_ms\t2\t20\t25\t20\t30\t30\n"
        );
        let ungrouped = Shape { stats: Path::list("scan_ms,memory.free_percent").unwrap(), ..Shape::default() };
        let (out, _) = run(&ungrouped, &lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(out, "field\tn\tmin\tmean\tp50\tp95\tmax\nscan_ms\t4\t1\t15.25\t10\t30\t30\nmemory.free_percent\t4\t50\t51.5\t51\t53\t53\n");
    }

    #[test]
    fn a_field_no_line_has_is_reported_with_the_fields_lines_do_have() {
        let shape = Shape { format: Format::Table(Path::list("scan_ms,memory.free_percnt").unwrap()), ..Shape::default() };
        let (_, unresolved) = run(&shape, &[&scan(1, 5.0)]);
        assert_eq!(unresolved.fields, ["memory.free_percnt"]);
        assert!(unresolved.known.contains(&"memory.free_percent".to_string()));
        assert!(run(&shape, &[]).1.fields.is_empty());
    }

    #[test]
    fn formats_and_aggregates_that_cannot_combine_are_refused() {
        let mut shape = Shape::default();
        shape.choose(Format::Brief).unwrap();
        assert!(shape.choose(Format::Table(vec![])).is_err());
        let grouped = Shape { group: Some(Group::parse("event").unwrap()), format: Format::Brief, ..Shape::default() };
        assert!(grouped.check(false).is_err());
        let limited = Shape { limit: Some(3), ..Shape::default() };
        assert!(limited.check(true).is_err());
        assert!(limited.check(false).is_ok());
    }
}
