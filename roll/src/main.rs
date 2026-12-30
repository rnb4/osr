use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    fmt::Write,
    fs,
    io::{self, BufRead, IsTerminal},
    ops::Range,
    path::{Component, Path, PathBuf},
    rc::Rc,
};

use anstyle::{AnsiColor, Style};
use clap::{Parser, ValueEnum};
use fastrand::Rng;
use tyche::{
    dice::{DieRoll, Rolled, roller::FastRand},
    expr::{Describe, Evaled, Expr, HasOpType, OpType},
};

const LONG_ABOUT: &str = "Dice Roller

Each argument is rolled as dice if it parses as a dice expression, \
otherwise it is read as a table file.

Tables have one entry per line. Blank lines and lines starting with # are ignored. \
Start each named section with a heading such as [encounters]. The first heading \
comes before any entries. Use \
roll tables.txt#lairs to pick from [lairs], or roll --template tables.txt#npc to \
render every line in [npc]. In a sectioned file, a bare filename selects the first section in either mode.

Backticks expand dice or roll on a table, e.g. `2d4` goblins from `lairs.txt`. \
Use `#lairs` for a section in the current file or `tables.txt#lairs` for a section \
in a file relative to the current one.

Numbers piped in on stdin pick table entries instead of random rolls, one per table \
argument, e.g. roll d4 | roll encounters.txt picks entry 2 when the d4 rolls 2. Lines \
that are not a whole number, like dice breakdowns, are ignored. Tables referenced \
inside entries are still rolled randomly.

Enable Bash section completion with source <(roll --completions bash).";

const DROPPED: Style = Style::new().dimmed().strikethrough();
const MARKER: Style = Style::new().dimmed();
const TOTAL: Style = Style::new().bold();
const ERROR: Style = AnsiColor::Red.on_default().bold();

#[derive(Parser, Debug)]
#[command(version, about, long_about = LONG_ABOUT)]
struct Args {
    /// Dice expressions, table files, or named sections, e.g. "1d20 + 2" encounters.txt#lairs
    #[arg(required_unless_present_any = ["completions", "complete_sections"])]
    rolls: Vec<String>,

    /// Print only totals and table entries
    #[arg(short, long)]
    quiet: bool,

    /// Always show the roll breakdown, even for a single die
    #[arg(short, long, conflicts_with = "quiet")]
    verbose: bool,

    /// Roll everything this many times [default: 1, or enough to use every piped number]
    #[arg(short = 'n', long, value_parser = clap::value_parser!(u32).range(1..))]
    count: Option<u32>,

    /// Print the sum of all dice totals at the end (with --quiet, print only the sum and table entries)
    #[arg(short, long)]
    sum: bool,

    /// Seed the RNG for repeatable rolls
    #[arg(long)]
    seed: Option<u64>,

    /// Render the whole file or selected section, expanding backtick rolls
    #[arg(short, long)]
    template: bool,

    /// Never pick the same table entry twice across --count rolls (tables inside entries can still repeat)
    #[arg(short, long)]
    unique: bool,

    /// Maximum number of tables deep one roll may go
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    max_depth: u32,

    /// Print a shell completion script for named sections
    #[arg(long, value_name = "SHELL", exclusive = true)]
    completions: Option<CompletionShell>,

    #[arg(long, hide = true, exclusive = true)]
    complete_sections: Option<String>,

    #[command(flatten)]
    color: colorchoice_clap::Color,
}

#[derive(Clone, Debug, ValueEnum)]
enum CompletionShell {
    Bash,
}

fn main() {
    let args = Args::parse();
    if let Some(CompletionShell::Bash) = args.completions {
        print!("{}", include_str!("roll.bash"));
        return;
    }
    if let Some(word) = args.complete_sections {
        for candidate in complete_sections(&word) {
            println!("{candidate}");
        }
        return;
    }
    args.color.write_global();

    let mut tables = Tables::new(args.max_depth as usize);
    let mut rolls = Vec::with_capacity(args.rolls.len());
    for text in &args.rolls {
        match tables.resolve(text, Path::new(""), args.template) {
            Ok(roll) => rolls.push(roll),
            Err(err) => return error(err),
        }
    }

    // Piped numbers pick entries for the tables named on the command line, in order.
    let table_count = rolls.iter().filter(|roll| matches!(roll, Roll::Table(key) if !key.template)).count();
    let piped = if table_count > 0 && !io::stdin().is_terminal() {
        match read_piped(io::stdin().lock()) {
            Ok(piped) => piped,
            Err(err) => return error(err),
        }
    } else {
        Vec::new()
    };
    let piping = !piped.is_empty();
    let count = args.count.unwrap_or_else(|| if piping { piped.len().div_ceil(table_count) as u32 } else { 1 });
    let piped_len = piped.len();
    let mut piped = piped.into_iter();

    // With --unique, the entries each table still has left to draw (0-based).
    let mut remaining: HashMap<&Key, Vec<usize>> = HashMap::new();
    if args.unique && !piping {
        let mut draws: HashMap<&Key, usize> = HashMap::new();
        for roll in &rolls {
            if let Roll::Table(key) = roll
                && !key.template
            {
                *draws.entry(key).or_default() += count as usize;
            }
        }
        for (key, draws) in draws {
            let table = &tables.tables[key];
            let len = table.entries.len();
            if draws > len {
                return error(format!(
                    "--unique needs {draws} different entries from \"{}\" but it has only {len}",
                    table.name
                ));
            }
            remaining.insert(key, (0..len).collect());
        }
    }

    let mut picks = args.seed.map_or_else(Rng::new, Rng::with_seed);
    let dice = FastRand::new(picks.fork());
    let mut rngs = Rngs { picks, dice };
    let mut sum: i64 = 0;
    let mut first = true;
    for _ in 0..count {
        for roll in &rolls {
            if !args.quiet && !first {
                anstream::println!();
            }
            first = false;

            match roll {
                Roll::Dice(expr) => {
                    let evaled = match expr.eval(&mut rngs.dice) {
                        Ok(evaled) => evaled,
                        Err(err) => return error(format!("could not roll dice: {err}")),
                    };
                    let total = match evaled.calc() {
                        Ok(total) => total,
                        Err(err) => return error(format!("could not total dice: {err}")),
                    };
                    sum += i64::from(total);

                    if args.quiet {
                        if !args.sum {
                            anstream::println!("{total}");
                        }
                    } else if args.verbose || !is_single_die(&evaled) {
                        anstream::println!("{TOTAL}{total}{TOTAL:#}\n{}", render(&evaled));
                    } else {
                        anstream::println!("{TOTAL}{total}{TOTAL:#}");
                    }
                }
                Roll::Table(key) if key.template => {
                    let outcome = match tables.roll(key, &mut rngs, None) {
                        Ok(outcome) => outcome,
                        Err(err) => return error(err),
                    };
                    anstream::println!("{}", outcome.text);
                    if args.verbose {
                        print_details(&outcome.details);
                    }
                }
                Roll::Table(key) => {
                    let pick = match piped.next() {
                        Some(pick) => Some(pick),
                        None if piping => return error(format!("ran out of piped numbers after {piped_len}")),
                        None => remaining.get_mut(key).map(|left| draw(left, &mut rngs.picks)),
                    };
                    let outcome = match tables.roll(key, &mut rngs, pick) {
                        Ok(outcome) => outcome,
                        Err(err) => return error(err),
                    };

                    if args.quiet {
                        anstream::println!("{}", outcome.text);
                        continue;
                    }
                    anstream::println!("{TOTAL}{}{TOTAL:#}", outcome.text);
                    if args.verbose {
                        print_details(&outcome.details);
                    }
                }
            }
        }
    }

    if args.sum {
        if args.quiet {
            anstream::println!("{sum}");
        } else {
            anstream::println!("\n{MARKER}sum:{MARKER:#} {TOTAL}{sum}{TOTAL:#}");
        }
    }
}

/// Removes a random entry from `left` and returns it as a pick (starting at 1).
/// `left` is never empty: --unique checks there are enough entries before rolling.
fn draw(left: &mut Vec<usize>, rng: &mut Rng) -> i64 {
    let index = left.swap_remove(rng.usize(..left.len()));
    index as i64 + 1
}

/// Shows every table pick, with each entry's rolls indented under it.
fn print_details(details: &[Detail]) {
    for detail in details {
        let indent = "  ".repeat(detail.depth);
        match &detail.kind {
            DetailKind::Pick { name, roll, sides } => {
                anstream::println!("{indent}{name} {MARKER}d{sides}{MARKER:#}[{roll}]");
            }
            DetailKind::Dice(evaled) => anstream::println!("{indent}  {}", render(evaled)),
        }
    }
}

fn error(message: impl std::fmt::Display) {
    anstream::eprintln!("{ERROR}error:{ERROR:#} {message}");
    std::process::exit(1);
}

/// Reads every line of `input` that is a whole number, e.g. the totals printed by another roll.
fn read_piped(input: impl BufRead) -> Result<Vec<i64>, String> {
    let mut numbers = Vec::new();
    let mut any_text = false;
    for line in input.lines() {
        let line = line.map_err(|err| format!("could not read piped input: {err}"))?;
        let line = line.trim();
        any_text |= !line.is_empty();
        if let Ok(number) = line.parse() {
            numbers.push(number);
        }
    }
    if any_text && numbers.is_empty() {
        return Err("piped input has no numbers to pick table entries with".into());
    }
    Ok(numbers)
}

/// Something to roll: dice, or a loaded table.
enum Roll {
    Dice(Expr),
    Table(Key),
}

/// Identifies a table or template within a canonical file.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    path: PathBuf,
    section: Option<String>,
    template: bool,
}

/// All tables reachable from the command line, loaded up front.
struct Tables {
    sources: HashMap<PathBuf, Rc<Source>>,
    tables: HashMap<Key, Table>,
    new_tables: Vec<Key>,
    max_depth: usize,
}

/// The original file and the locations of its named sections, in file order.
struct Source {
    text: String,
    sections: Vec<Section>,
}

struct Section {
    name: String,
    body: Range<usize>,
    header_line: usize,
}

/// A list of entries rolled on with equal odds. A template has one entry covering its entire body.
struct Table {
    name: String,
    entries: Vec<Vec<Segment>>,
}

enum Segment {
    Text(String),
    Roll(Roll),
}

/// The random sources used while rolling.
struct Rngs {
    picks: Rng,
    dice: FastRand,
}

/// The text of a table roll, plus how it was produced.
struct Outcome<'a> {
    text: String,
    details: Vec<Detail<'a>>,
}

/// One step of a table roll. `depth` is 0 for the table rolled directly.
struct Detail<'a> {
    depth: usize,
    kind: DetailKind<'a>,
}

enum DetailKind<'a> {
    Pick { name: &'a str, roll: usize, sides: usize },
    Dice(Evaled<'a>),
}

impl Source {
    fn new(text: String, path: &str) -> Result<Self, String> {
        let mut sections: Vec<Section> = Vec::new();
        let first_content = text.lines().map(str::trim).find(|line| !line.is_empty() && !line.starts_with('#'));
        if first_content.and_then(section_header).is_some() {
            let mut names = HashSet::new();
            let mut offset = 0;
            for (i, line) in text.split_inclusive('\n').enumerate() {
                let start = offset;
                offset += line.len();
                let Some(name) = section_header(line.trim()) else { continue };
                let header_line = i + 1;
                if name.is_empty() || name.contains(['[', ']', '#', '`']) {
                    return Err(format!("{path} line {header_line}: invalid section name {name:?}"));
                }
                if !names.insert(name) {
                    return Err(format!("{path} line {header_line}: duplicate section [{name}]"));
                }
                if let Some(previous) = sections.last_mut() {
                    previous.body.end = start;
                }
                sections.push(Section { name: name.into(), body: offset..text.len(), header_line });
            }
        }
        Ok(Self { text, sections })
    }
}

/// The name in a standalone bracketed heading. The caller validates it in sectioned files.
fn section_header(line: &str) -> Option<&str> {
    Some(line.strip_prefix('[')?.strip_suffix(']')?.trim())
}

fn complete_sections(word: &str) -> Vec<String> {
    let Some((file, prefix)) = word.rsplit_once('#') else { return Vec::new() };
    let path = match file.strip_prefix("~/") {
        Some(relative) => {
            let Some(home) = std::env::var_os("HOME") else { return Vec::new() };
            PathBuf::from(home).join(relative)
        }
        None => PathBuf::from(file),
    };
    if !path.is_file() {
        return Vec::new();
    }
    let Ok(text) = fs::read_to_string(&path) else { return Vec::new() };
    let Ok(source) = Source::new(text, file) else { return Vec::new() };
    source
        .sections
        .into_iter()
        .filter(|section| section.name.starts_with(prefix.trim_start()))
        .filter_map(|section| {
            // An existing literal filename would take precedence over this section.
            let mut literal = path.as_os_str().to_os_string();
            literal.push("#");
            literal.push(&section.name);
            (!Path::new(&literal).is_file()).then(|| format!("{file}#{}", section.name))
        })
        .collect()
}

impl Tables {
    fn new(max_depth: usize) -> Self {
        Self { sources: HashMap::new(), tables: HashMap::new(), new_tables: Vec::new(), max_depth }
    }

    /// Resolves one command-line roll and loads all the tables it references.
    fn resolve(&mut self, text: &str, dir: &Path, template: bool) -> Result<Roll, String> {
        let roll = self.resolve_from(text, dir, None, template);
        if roll.is_err() {
            // A failed load can leave new tables pointing to other unfinished tables.
            for key in self.new_tables.drain(..) {
                self.tables.remove(&key);
            }
        } else {
            self.new_tables.clear();
        }
        roll
    }

    fn resolve_from(&mut self, text: &str, dir: &Path, source: Option<&Path>, template: bool) -> Result<Roll, String> {
        let dice_err = match text.parse::<Expr>() {
            Ok(expr) => return Ok(Roll::Dice(expr)),
            Err(err) => err,
        };
        let file_err = || format!("\"{text}\" is not dice or a table file: {dice_err}");
        let path = dir.join(text);
        let (path, selector) = if path.is_file() {
            (path, None)
        } else {
            let (file, selector) = text.rsplit_once('#').ok_or_else(file_err)?;
            let selector = selector.trim();
            if selector.is_empty() {
                return Err(format!("missing section name in \"{text}\""));
            }
            let path = if file.is_empty() {
                source.ok_or_else(|| format!("\"{text}\" needs a filename outside a table or template"))?.to_path_buf()
            } else {
                let path = dir.join(file);
                if !path.is_file() {
                    return Err(file_err());
                }
                path
            };
            (path, Some(selector))
        };
        self.load(&path, selector, template).map(Roll::Table)
    }

    fn load(&mut self, path: &Path, selector: Option<&str>, template: bool) -> Result<Key, String> {
        let mut name = tidy(path).display().to_string();
        let kind = if template { "template" } else { "table" };
        let read_err = |err| format!("could not read {kind} \"{name}\": {err}");
        let canonical = fs::canonicalize(path).map_err(read_err)?;
        let source = match self.sources.entry(canonical.clone()) {
            Entry::Occupied(entry) => Rc::clone(entry.get()),
            Entry::Vacant(entry) => {
                let text = fs::read_to_string(path).map_err(read_err)?;
                Rc::clone(entry.insert(Rc::new(Source::new(text, &name)?)))
            }
        };
        let section = match selector {
            Some(selector) => Some(
                source
                    .sections
                    .iter()
                    .find(|section| section.name == selector)
                    .ok_or_else(|| format!("\"{name}\" has no section \"{selector}\""))?,
            ),
            None => source.sections.first(),
        };
        let key = Key { path: canonical, section: section.map(|section| section.name.clone()), template };
        if self.tables.contains_key(&key) {
            return Ok(key);
        }
        let (text, first_line) = if let Some(section) = section {
            name.push('#');
            name.push_str(&section.name);
            (&source.text[section.body.clone()], section.header_line + 1)
        } else {
            (source.text.as_str(), 1)
        };

        // Register before parsing entries so tables that reference each other terminate.
        self.new_tables.push(key.clone());
        self.tables.insert(key.clone(), Table { name: name.clone(), entries: Vec::new() });

        let entries = if template {
            vec![self.parse_template(text, path, &name, first_line)?]
        } else {
            self.parse_table(text, path, &name, first_line)?
        };
        self.tables.get_mut(&key).expect("registered above").entries = entries;
        Ok(key)
    }

    /// One entry per line, skipping blank lines and # comments.
    fn parse_table(
        &mut self,
        text: &str,
        path: &Path,
        name: &str,
        first_line: usize,
    ) -> Result<Vec<Vec<Segment>>, String> {
        let mut entries = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let entry = self.parse_entry(line, path).map_err(|err| format!("{name} line {}: {err}", first_line + i))?;
            entries.push(entry);
        }
        if entries.is_empty() {
            return Err(format!("table \"{name}\" has no entries"));
        }
        Ok(entries)
    }

    /// The entire body as one entry, every line kept as written. Rolls may not span lines.
    fn parse_template(
        &mut self,
        text: &str,
        path: &Path,
        name: &str,
        first_line: usize,
    ) -> Result<Vec<Segment>, String> {
        let mut entry = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if i > 0 {
                entry.push(Segment::Text("\n".into()));
            }
            entry.extend(self.parse_entry(line, path).map_err(|err| format!("{name} line {}: {err}", first_line + i))?);
        }
        Ok(entry)
    }

    fn parse_entry(&mut self, line: &str, path: &Path) -> Result<Vec<Segment>, String> {
        if line.matches('`').count() % 2 == 1 {
            return Err("unclosed `".into());
        }
        let mut segments = Vec::new();
        let dir = path.parent().unwrap_or(Path::new(""));
        // Splitting on backticks alternates plain text and roll references.
        for (i, part) in line.split('`').enumerate() {
            if i % 2 == 0 {
                if !part.is_empty() {
                    segments.push(Segment::Text(part.into()));
                }
            } else {
                let part = part.trim();
                if part.is_empty() {
                    return Err("empty ``".into());
                }
                segments.push(Segment::Roll(self.resolve_from(part, dir, Some(path), false)?));
            }
        }
        Ok(segments)
    }

    /// Rolls on the table `key`, expanding any dice and tables in the picked entry.
    /// `pick` chooses the entry (starting at 1) instead of a random roll.
    fn roll(&self, key: &Key, rngs: &mut Rngs, pick: Option<i64>) -> Result<Outcome<'_>, String> {
        let mut outcome = Outcome { text: String::new(), details: Vec::new() };
        self.roll_into(key, 0, rngs, pick, &mut outcome)?;
        Ok(outcome)
    }

    fn roll_into<'a>(
        &'a self,
        key: &Key,
        depth: usize,
        rngs: &mut Rngs,
        pick: Option<i64>,
        out: &mut Outcome<'a>,
    ) -> Result<(), String> {
        let table = &self.tables[key];
        if depth >= self.max_depth {
            let max = self.max_depth;
            return Err(format!("\"{}\" is nested deeper than max depth {max}", table.name));
        }

        let len = table.entries.len();
        let index = match pick {
            Some(pick) => match usize::try_from(pick) {
                Ok(pick @ 1..) if pick <= len => pick - 1,
                _ => return Err(format!("{pick} is not an entry of \"{}\" (1-{len})", table.name)),
            },
            None => rngs.picks.usize(..len),
        };
        // A template's single entry is not a pick worth showing.
        if !key.template {
            let kind = DetailKind::Pick { name: &table.name, roll: index + 1, sides: len };
            out.details.push(Detail { depth, kind });
        }

        for segment in &table.entries[index] {
            match segment {
                Segment::Text(text) => out.text.push_str(text),
                Segment::Roll(Roll::Dice(expr)) => {
                    let dice_err =
                        |err: &dyn std::fmt::Display| format!("could not roll dice in \"{}\": {err}", table.name);
                    let evaled = expr.eval(&mut rngs.dice).map_err(|err| dice_err(&err))?;
                    let total = evaled.calc().map_err(|err| dice_err(&err))?;
                    let _ = write!(out.text, "{total}");
                    out.details.push(Detail { depth, kind: DetailKind::Dice(evaled) });
                }
                Segment::Roll(Roll::Table(key)) => self.roll_into(key, depth + 1, rngs, None, out)?,
            }
        }
        Ok(())
    }
}

/// Removes `.` and `dir/..` from a path for display, without touching the filesystem.
fn tidy(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            _ => out.push(component),
        }
    }
    out
}

fn is_single_die(evaled: &Evaled) -> bool {
    matches!(evaled, Evaled::Dice(rolled) if rolled.dice.count == 1 && rolled.dice.modifiers.is_empty())
}

fn render(evaled: &Evaled) -> String {
    match evaled {
        Evaled::Num(x) => x.to_string(),
        Evaled::Dice(rolled) => render_rolled(rolled),
        Evaled::Neg(x) if x.is_value() => format!("-{}", render(x)),
        Evaled::Neg(x) => format!("-({})", render(x)),
        Evaled::Add(a, b) => render_binary(evaled, '+', a, b),
        Evaled::Sub(a, b) => render_binary(evaled, '-', a, b),
        Evaled::Mul(a, b) => render_binary(evaled, '*', a, b),
        Evaled::DivDown(a, b) => render_binary(evaled, '/', a, b),
        Evaled::DivUp(a, b) => render_binary(evaled, '\\', a, b),
        _ => evaled.describe(None),
    }
}

fn render_binary(parent: &Evaled, op: char, a: &Evaled, b: &Evaled) -> String {
    let side = |child: &Evaled| {
        let wrap = matches!(
            (parent.op_type(), child.op_type()),
            (OpType::Additive | OpType::Unary, OpType::Multiplicative)
                | (OpType::Multiplicative | OpType::Unary, OpType::Additive)
                | (OpType::Unary, OpType::Unary)
        );
        if wrap { format!("({})", render(child)) } else { render(child) }
    };
    format!("{} {op} {}", side(a), side(b))
}

fn render_rolled(rolled: &Rolled) -> String {
    let rolls: Vec<String> = rolled.rolls.iter().map(render_roll).collect();
    format!("{}[{}]", rolled.dice, rolls.join(", "))
}

fn render_roll(roll: &DieRoll) -> String {
    let mut out = if roll.is_dropped() { format!("{DROPPED}{}{DROPPED:#}", roll.val) } else { roll.val.to_string() };
    if roll.is_changed() {
        let _ = write!(out, " {MARKER}(m){MARKER:#}");
    }
    if roll.is_dropped() {
        let _ = write!(out, " {MARKER}(d){MARKER:#}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use fastrand::Rng;
    use tyche::{
        dice::roller::FastRand,
        expr::{Describe, Expr},
    };

    use super::{Rngs, Roll, Tables, complete_sections, draw, read_piped, render, tidy};

    #[test]
    fn draw_never_repeats() {
        let mut left: Vec<usize> = (0..5).collect();
        let mut rng = Rng::with_seed(7);
        let mut picks: Vec<i64> = (0..5).map(|_| draw(&mut left, &mut rng)).collect();
        picks.sort();
        assert_eq!(picks, vec![1, 2, 3, 4, 5]);
        assert!(left.is_empty());
    }

    #[test]
    fn render_matches_describe_without_drops() {
        let expr: Expr = "-(1d4 + 2) * 3d6 - 5".parse().expect("parse failed");
        let evaled = expr.eval(&mut FastRand::default()).expect("eval failed");
        assert_eq!(render(&evaled), evaled.describe(None));
    }

    #[test]
    fn same_seed_same_rolls() {
        let expr: Expr = "4d6kh3 + 2d8".parse().expect("parse failed");
        let roll = |seed| {
            let evaled = expr.eval(&mut FastRand::with_seed(seed)).expect("eval failed");
            render(&evaled)
        };
        assert_eq!(roll(42), roll(42));
    }

    #[test]
    fn tidy_removes_dot_segments() {
        assert_eq!(tidy(Path::new("lairs/../monsters/./m.txt")), Path::new("monsters/m.txt"));
        assert_eq!(tidy(Path::new("../a/../../b.txt")), Path::new("../../b.txt"));
    }

    fn dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("roll-test-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    fn rngs(seed: u64) -> Rngs {
        Rngs { picks: Rng::with_seed(seed), dice: FastRand::with_seed(seed) }
    }

    fn roll_text(tables: &Tables, roll: &Roll, seed: u64) -> Result<String, String> {
        let Roll::Table(key) = roll else { panic!("expected table") };
        tables.roll(key, &mut rngs(seed), None).map(|outcome| outcome.text)
    }

    #[test]
    fn skips_comments_and_expands_dice() {
        let dir = dir("dice");
        fs::write(dir.join("t.txt"), "# comment\n\n  A `1d1 + 1` b  \n").unwrap();
        let mut tables = Tables::new(10);
        let roll = tables.resolve("t.txt", &dir, false).unwrap();
        assert_eq!(roll_text(&tables, &roll, 1).unwrap(), "A 2 b");
    }

    #[test]
    fn nested_tables_resolve_relative_to_their_file() {
        let dir = dir("nested");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/a.txt"), "got `b.txt`").unwrap();
        fs::write(dir.join("sub/b.txt"), "B").unwrap();
        let mut tables = Tables::new(10);
        let roll = tables.resolve("sub/a.txt", &dir, false).unwrap();
        assert_eq!(roll_text(&tables, &roll, 1).unwrap(), "got B");
    }

    #[test]
    fn self_reference_loads_but_hits_max_depth() {
        let dir = dir("loop");
        fs::write(dir.join("a.txt"), "`a.txt`").unwrap();
        let mut tables = Tables::new(5);
        let roll = tables.resolve("a.txt", &dir, false).unwrap();
        let err = roll_text(&tables, &roll, 1).unwrap_err();
        assert!(err.contains("max depth 5"), "{err}");
    }

    #[test]
    fn bad_entries_report_line() {
        let dir = dir("bad");
        fs::write(dir.join("unclosed.txt"), "ok\n`1d6").unwrap();
        fs::write(dir.join("missing.txt"), "# c\n`nope.txt`").unwrap();
        fs::write(dir.join("empty.txt"), "# only a comment\n").unwrap();
        let mut tables = Tables::new(10);
        let err = |tables: &mut Tables, name| tables.resolve(name, &dir, false).err().expect("should fail");
        assert!(err(&mut tables, "unclosed.txt").ends_with("unclosed.txt line 2: unclosed `"));
        assert!(err(&mut tables, "missing.txt").contains("missing.txt line 2: \"nope.txt\" is not dice"));
        assert!(err(&mut tables, "empty.txt").contains("has no entries"));
    }

    #[test]
    fn same_seed_same_picks() {
        let dir = dir("seed");
        fs::write(dir.join("t.txt"), "a `1d6`\nb `1d20`\nc\nd\ne\nf").unwrap();
        let mut tables = Tables::new(10);
        let roll = tables.resolve("t.txt", &dir, false).unwrap();
        let picks = |seed| (0..10u64).map(|i| roll_text(&tables, &roll, seed + i).unwrap()).collect::<Vec<_>>();
        assert_eq!(picks(42), picks(42));
    }

    #[test]
    fn piped_input_keeps_only_whole_numbers() {
        let input = "2\n5\n2d4[2, 3]\n\nsum: 7\n  -1 \n";
        assert_eq!(read_piped(input.as_bytes()).unwrap(), vec![2, 5, -1]);
        assert_eq!(read_piped("".as_bytes()).unwrap(), Vec::<i64>::new());
        assert!(read_piped("wolves (3)\n".as_bytes()).unwrap_err().contains("no numbers"));
    }

    #[test]
    fn pick_chooses_entry_and_nested_tables_stay_random() {
        let dir = dir("pick");
        fs::write(dir.join("t.txt"), "a\nb `u.txt`\nc").unwrap();
        fs::write(dir.join("u.txt"), "x\ny").unwrap();
        let mut tables = Tables::new(10);
        let Roll::Table(key) = tables.resolve("t.txt", &dir, false).unwrap() else { panic!("expected table") };
        let pick = |pick| tables.roll(&key, &mut rngs(1), Some(pick)).map(|outcome| outcome.text);
        assert_eq!(pick(1).unwrap(), "a");
        assert!(["b x", "b y"].contains(&pick(2).unwrap().as_str()));
        assert_eq!(pick(3).unwrap(), "c");
        for bad in [0, 4, -1] {
            assert!(pick(bad).unwrap_err().contains("t.txt\" (1-3)"));
        }
    }

    #[test]
    fn template_keeps_every_line_and_expands_rolls() {
        let dir = dir("template");
        fs::write(dir.join("npc.txt"), "# NPC\n\nName: `names.txt`\nHP: `1d1 + 1`\n").unwrap();
        fs::write(dir.join("names.txt"), "# comment\nBob").unwrap();
        let mut tables = Tables::new(10);
        let roll = tables.resolve("npc.txt", &dir, true).unwrap();
        assert_eq!(roll_text(&tables, &roll, 1).unwrap(), "# NPC\n\nName: Bob\nHP: 2");
    }

    #[test]
    fn same_file_loads_as_table_and_template() {
        let dir = dir("both");
        fs::write(dir.join("t.txt"), "a\nb").unwrap();
        let mut tables = Tables::new(10);
        let table = tables.resolve("t.txt", &dir, false).unwrap();
        let template = tables.resolve("t.txt", &dir, true).unwrap();
        assert_eq!(roll_text(&tables, &template, 1).unwrap(), "a\nb");
        assert!(["a", "b"].contains(&roll_text(&tables, &table, 1).unwrap().as_str()));
    }

    #[test]
    fn template_errors_report_line() {
        let dir = dir("template-bad");
        fs::write(dir.join("t.txt"), "fine\n`1d6\n`").unwrap();
        let mut tables = Tables::new(10);
        let err = tables.resolve("t.txt", &dir, true).err().expect("should fail");
        assert!(err.ends_with("t.txt line 2: unclosed `"), "{err}");
    }

    #[test]
    fn named_tables_select_and_number_entries_by_section() {
        let dir = dir("named");
        fs::write(dir.join("t.txt"), "# note\r\n\r\n [ first ] \r\nA\r\n[ second table ]\r\nB\r\n# note\r\nC").unwrap();
        let mut tables = Tables::new(10);
        let Roll::Table(first) = tables.resolve("t.txt", &dir, false).unwrap() else { panic!("expected table") };
        let Roll::Table(alias) = tables.resolve("./t.txt#first", &dir, false).unwrap() else {
            panic!("expected table")
        };
        let Roll::Table(second) = tables.resolve("t.txt#second table", &dir, false).unwrap() else {
            panic!("expected table")
        };
        assert!(first == alias);
        assert!(first != second);
        let pick = |key, n| tables.roll(key, &mut rngs(1), Some(n)).map(|outcome| outcome.text);
        assert_eq!(pick(&first, 1).unwrap(), "A");
        assert_eq!(pick(&second, 1).unwrap(), "B");
        assert_eq!(pick(&second, 2).unwrap(), "C");
        assert!(pick(&second, 3).unwrap_err().ends_with("t.txt#second table\" (1-2)"));
    }

    #[test]
    fn named_templates_keep_body_and_roll_referenced_sections_as_tables() {
        let dir = dir("named-template");
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(
            dir.join("sub/t.txt"),
            "# file note\n[npc]\n# character\n  Name: `#names`  \n\nHP: `1d1 + 1`\n[sign]\nHere: `../places.txt#town`\n[names]\n# note\nBob\n",
        ).unwrap();
        fs::write(dir.join("places.txt"), "[village]\nOther\n[town]\nCrossroads").unwrap();
        let mut tables = Tables::new(10);
        let first = tables.resolve("sub/t.txt", &dir, true).unwrap();
        let sign = tables.resolve("sub/t.txt#sign", &dir, true).unwrap();
        let names = tables.resolve("sub/t.txt#names", &dir, true).unwrap();
        assert_eq!(roll_text(&tables, &first, 1).unwrap(), "# character\n  Name: Bob  \n\nHP: 2");
        assert_eq!(roll_text(&tables, &sign, 1).unwrap(), "Here: Crossroads");
        assert_eq!(roll_text(&tables, &names, 1).unwrap(), "# note\nBob");
    }

    #[test]
    fn cycles_between_named_sections_hit_max_depth() {
        let dir = dir("named-cycle");
        fs::write(dir.join("t.txt"), "[one]\n`#two`\n[two]\n`t.txt#one`").unwrap();
        let mut tables = Tables::new(5);
        let roll = tables.resolve("t.txt", &dir, false).unwrap();
        let err = roll_text(&tables, &roll, 1).unwrap_err();
        assert!(err.ends_with("t.txt#two\" is nested deeper than max depth 5"), "{err}");
    }

    #[test]
    fn named_section_errors_report_the_file_and_original_line() {
        let dir = dir("named-errors");
        fs::write(dir.join("t.txt"), "# note\n[ok]\nA\n[bad]\n\n`1d6\n[empty]\n# note\n").unwrap();
        fs::write(dir.join("duplicate.txt"), "[same]\nA\n[ same ]\nB").unwrap();
        fs::write(dir.join("invalid.txt"), "[bad#name]\nA").unwrap();
        let mut tables = Tables::new(10);
        let ok = tables.resolve("t.txt", &dir, false).unwrap();
        let mut err = |name, template| tables.resolve(name, &dir, template).err().expect("should fail");
        assert!(err("t.txt#OK", false).ends_with("t.txt\" has no section \"OK\""));
        assert!(err("t.txt#", false).contains("missing section name"));
        assert!(err("t.txt#empty", false).ends_with("t.txt#empty\" has no entries"));
        for template in [false, true] {
            assert!(err("t.txt#bad", template).ends_with("t.txt#bad line 6: unclosed `"));
        }
        assert!(err("duplicate.txt", false).ends_with("duplicate.txt line 3: duplicate section [same]"));
        assert!(err("invalid.txt", true).ends_with("invalid.txt line 1: invalid section name \"bad#name\""));
        assert_eq!(roll_text(&tables, &ok, 1).unwrap(), "A");
    }

    #[test]
    fn failed_section_load_discards_new_tables_in_the_cycle() {
        let dir = dir("named-failed-cycle");
        fs::write(dir.join("t.txt"), "[one]\n`#two`\n`unclosed\n[two]\n`#one`").unwrap();
        let mut tables = Tables::new(10);
        assert!(tables.resolve("t.txt", &dir, false).is_err());
        let err = tables.resolve("t.txt#two", &dir, false).err().expect("should fail");
        assert!(err.ends_with("t.txt#one line 3: unclosed `"), "{err}");
    }

    #[test]
    fn literal_hash_paths_and_bracketed_legacy_entries_still_work() {
        let dir = dir("named-literal");
        fs::write(dir.join("t.txt"), "[one]\nA").unwrap();
        fs::write(dir.join("t.txt#one"), "literal\n[bracketed entry]").unwrap();
        fs::write(dir.join("more#tables.txt"), "[one]\nB").unwrap();
        let mut tables = Tables::new(10);
        let Roll::Table(literal) = tables.resolve("t.txt#one", &dir, false).unwrap() else { panic!("expected table") };
        let named = tables.resolve("more#tables.txt#one", &dir, false).unwrap();
        assert_eq!(tables.roll(&literal, &mut rngs(1), Some(2)).unwrap().text, "[bracketed entry]");
        assert_eq!(roll_text(&tables, &named, 1).unwrap(), "B");
    }

    #[test]
    fn section_completion_lists_matching_headers_without_loading_entries() {
        let dir = dir("section-completion");
        let file = dir.join("my# tables.txt");
        fs::write(&file, "# note\n[lairs]\n`missing.txt`\n[lair names]\nName\n[monsters]\nTroll").unwrap();
        let file = file.to_str().unwrap();
        let complete = |prefix| complete_sections(&format!("{file}#{prefix}"));
        assert_eq!(complete("lair"), [format!("{file}#lairs"), format!("{file}#lair names")]);
        assert!(complete("Lair").is_empty());

        fs::write(format!("{file}#lairs"), "literal").unwrap();
        assert_eq!(complete("lair"), [format!("{file}#lair names")]);
        assert!(complete_sections(file).is_empty());
    }
}
