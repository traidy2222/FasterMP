//! Two-pass compatibility for keys exported after data. Never execute SQL here.
//! The caller supplies the same immutable stream twice and authorizes the
//! rewritten CREATE and each generated index as normal in one transaction.
use super::translate::{at, close, identifier, parts, tokenize};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Plan {
    tables: HashMap<String, Table>,
    /// Dropped, and not made again yet.
    dropped: HashMap<String, usize>,
    /// Every table the file drops or replaces rows of, to compare how many
    /// it has before and after.
    pub(super) replaced: std::collections::BTreeSet<String>,
    bytes: usize,
}

#[derive(Default)]
struct Table {
    line: usize,
    keys: Vec<String>,
    modified: Option<(String, String)>,
    seed: Option<i64>,
    alters: HashSet<String>,
}

fn name(t: &[&str], i: usize) -> Result<String, String> {
    Ok(identifier(t.get(i).ok_or("missing table or column")?)?.to_ascii_lowercase())
}

fn table_index(t: &[&str]) -> usize {
    if at(t, 2, &["IF", "NOT", "EXISTS"]) {
        5
    } else {
        2
    }
}

// Match the integer type, width and options exactly, allowing only the
// appended AUTO_INCREMENT keyword and the quoting/case of plain names.
fn integer_spec(t: &[&str]) -> Result<String, String> {
    let kind = t.get(1).ok_or("missing integer type")?.to_ascii_uppercase();
    if !matches!(
        kind.as_str(),
        "INT" | "INTEGER" | "BIGINT" | "MEDIUMINT" | "SMALLINT" | "TINYINT"
    ) {
        return Err("only integer AUTO_INCREMENT exports can be folded".into());
    }
    let mut i = 2;
    if at(t, i, &["("]) {
        if !at(t, i + 2, &[")"]) || t[i + 1].parse::<u32>().unwrap_or(0) == 0 {
            return Err("invalid integer width".into());
        }
        i += 3;
    }
    if at(t, i, &["UNSIGNED"]) {
        i += 1;
    }
    if at(t, i, &["NOT", "NULL"]) {
        i += 2;
    }
    if i != t.len() {
        return Err("unsupported change to AUTO_INCREMENT column".into());
    }
    Ok(t[1..].join(" ").to_ascii_uppercase())
}

fn key(t: &[&str]) -> bool {
    at(t, 0, &["ADD", "PRIMARY", "KEY"])
        || at(t, 0, &["ADD", "KEY"])
        || at(t, 0, &["ADD", "INDEX"])
        || at(t, 0, &["ADD", "UNIQUE", "KEY"])
        || at(t, 0, &["ADD", "UNIQUE", "INDEX"])
}

fn check_key(t: &[&str]) -> Result<(), String> {
    let primary = at(t, 0, &["PRIMARY", "KEY"]);
    let open = 2 + usize::from(at(t, 0, &["UNIQUE"]));
    if !primary {
        name(t, open - 1)?;
    }
    let end = close(t, open)?;
    if t.len() != end + 1 && !(t.len() == end + 3 && at(t, end + 1, &["USING", "BTREE"])) {
        return Err("unsupported trailing index options".into());
    }
    for part in parts(&t[open + 1..end])? {
        name(part, 0)?;
        let mut i = 1;
        if !primary && !at(t, 0, &["UNIQUE"]) && at(part, i, &["("]) {
            if !at(part, 3, &[")"]) || part[2].parse::<u32>().unwrap_or(0) == 0 {
                return Err("invalid index prefix".into());
            }
            i = 4;
        }
        if at(part, i, &["ASC"]) || at(part, i, &["DESC"]) {
            i += 1;
        }
        if i != part.len() {
            return Err("unsupported index column expression".into());
        }
    }
    Ok(())
}

fn fold_candidate(t: &[&str]) -> bool {
    key(t) || at(t, 0, &["MODIFY"]) || at(t, 0, &["AUTO_INCREMENT"])
}

// Only parse DDL. In particular a large extended INSERT does not have to be
// tokenized in the planning pass. The splitter strips comments first.
fn ddl(sql: &str) -> bool {
    let head = sql.trim_start().as_bytes();
    [b"CREATE".as_slice(), b"ALTER", b"DROP"]
        .iter()
        .any(|prefix| {
            head.get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        })
}

impl Plan {
    pub(super) fn folded(&self, table: &str) -> bool {
        self.tables
            .get(&table.to_ascii_lowercase())
            .is_some_and(|x| !x.alters.is_empty())
    }

    /// A file cut short after a DROP would only take the table away.
    pub(super) fn finish(&self) -> Result<(), String> {
        match self.dropped.iter().min_by_key(|(_, line)| **line) {
            Some((table, line)) => Err(format!(
                "line {line}: {table} is dropped but never made again; is the file complete?"
            )),
            None => Ok(()),
        }
    }

    pub(super) fn observe(&mut self, sql: &str, line: usize) -> Result<(), String> {
        if !ddl(sql) {
            if sql.trim_start().get(..7).is_some_and(|s| s.eq_ignore_ascii_case("REPLACE")) {
                // The name is before the first bracket; the rows can be many.
                let t = tokenize(sql.split('(').next().unwrap_or(sql), false)?;
                self.replaced.insert(name(&t, 1 + usize::from(at(&t, 1, &["INTO"])))?);
                if self.replaced.len() > 10_000 {
                    return Err("too many tables".into());
                }
            }
            return Ok(());
        }
        let t = tokenize(sql, false)?;
        if at(&t, 0, &["CREATE", "TABLE"]) {
            let table = name(&t, table_index(&t))?;
            self.dropped.remove(&table);
            if self.tables.contains_key(&table) {
                return Err("ambiguous duplicate CREATE TABLE".into());
            }
            self.bytes += table.len() + 256;
            if self.bytes > 64 << 20 {
                return Err("too much schema metadata".into());
            }
            self.tables.insert(
                table,
                Table {
                    line,
                    ..Table::default()
                },
            );
        } else if at(&t, 0, &["DROP", "TABLE"]) {
            let i = if at(&t, 2, &["IF", "EXISTS"]) { 4 } else { 2 };
            if t.len() != i + 1 || self.tables.contains_key(&name(&t, i)?) {
                return Err("DROP must name a single table before its CREATE".into());
            }
            self.bytes += t[i].len() + 128;
            if self.bytes > 64 << 20 {
                return Err("too much schema metadata".into());
            }
            self.dropped.insert(name(&t, i)?, line);
            self.replaced.insert(name(&t, i)?);
        } else if at(&t, 0, &["ALTER", "TABLE"]) {
            let table = name(&t, 2)?;
            let changes = parts(&t[3..])?;
            let entry = self
                .tables
                .get_mut(&table)
                .ok_or("ALTER requires earlier CREATE TABLE in this dump")?;
            if !changes.iter().any(|x| fold_candidate(x)) {
                return Err("only exported keys and AUTO_INCREMENT can be folded".into());
            }
            self.bytes += sql.len() * 3 + 128;
            if self.bytes > 64 << 20 {
                return Err("too much deferred ALTER metadata".into());
            }
            for change in changes {
                if key(change) {
                    check_key(&change[1..])?;
                    entry.keys.push(change[1..].join(" "));
                } else if at(change, 0, &["MODIFY"]) {
                    let start = 1 + usize::from(at(change, 1, &["COLUMN"]));
                    if entry.modified.is_some()
                        || change.len() < start + 3
                        || !at(change, change.len() - 1, &["AUTO_INCREMENT"])
                    {
                        return Err(
                            "only one same-type MODIFY ... AUTO_INCREMENT is supported".into()
                        );
                    }
                    let field = &change[start..change.len() - 1];
                    entry.modified = Some((name(field, 0)?, integer_spec(field)?));
                } else if at(change, 0, &["AUTO_INCREMENT"]) {
                    let i = 1 + usize::from(at(change, 1, &["="]));
                    if entry.seed.is_some() || change.len() != i + 1 {
                        return Err("invalid or duplicate AUTO_INCREMENT seed".into());
                    }
                    let seed = change[i]
                        .parse::<i64>()
                        .map_err(|_| "invalid AUTO_INCREMENT start")?;
                    if seed < 1 {
                        return Err("expected positive AUTO_INCREMENT start".into());
                    }
                    entry.seed = Some(seed);
                } else {
                    return Err("split unrelated ALTER changes from exported keys".into());
                }
            }
            if !entry.alters.insert(sql.to_owned()) {
                return Err("duplicate exported ALTER".into());
            }
        }
        Ok(())
    }

    pub(super) fn rewrite(&self, sql: &str) -> Result<Option<String>, String> {
        if !ddl(sql) {
            return Ok(Some(sql.into()));
        }
        let t = tokenize(sql, false)?;
        if at(&t, 0, &["ALTER", "TABLE"]) {
            let entry = self
                .tables
                .get(&name(&t, 2)?)
                .ok_or("unknown ALTER table")?;
            if entry.alters.contains(sql) {
                return Ok(None);
            }
            if parts(&t[3..])?.iter().any(|x| fold_candidate(x)) {
                return Err("ALTER changed since planning".into());
            }
        }
        if !at(&t, 0, &["CREATE", "TABLE"]) {
            return Ok(Some(sql.into()));
        }
        let table = table_index(&t);
        let entry = self
            .tables
            .get(&name(&t, table)?)
            .ok_or("unknown CREATE TABLE")?;
        if entry.alters.is_empty() {
            return Ok(Some(sql.into()));
        }
        let end = close(&t, table + 1)?;
        let mut fields = Vec::new();
        let mut found = false;
        for field in parts(&t[table + 2..end])? {
            let mut original = field.join(" ");
            if let Some((column, spec)) = &entry.modified
                && identifier(field[0]).is_ok_and(|id| id.eq_ignore_ascii_case(column))
            {
                if found || &integer_spec(field)? != spec {
                    return Err(format!("MODIFY differs from CREATE at line {}", entry.line));
                }
                found = true;
                original.push_str(" AUTO_INCREMENT");
            }
            fields.push(original);
        }
        if !found && entry.modified.is_some() {
            return Err("MODIFY column absent in CREATE".into());
        }
        fields.extend(entry.keys.iter().cloned());
        let mut result = format!(
            "{} ({}) {}",
            t[..=table].join(" "),
            fields.join(", "),
            t[end + 1..].join(" ")
        );
        if let Some(n) = entry.seed {
            result.push_str(&format!(" AUTO_INCREMENT={n}"));
        }
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::super::translate::plan_import;
    use super::*;

    #[test]
    fn keys_and_numbering_fold_before_data() {
        let statements = [
            "DROP TABLE IF EXISTS `cars`",
            "CREATE TABLE `cars` (`id` INT(11) NOT NULL, `plate` VARCHAR(40), parked TINYINT(1), stamp DATETIME, tags JSON)",
            r#"INSERT INTO `cars` VALUES (4,'it\'s; ok',1,'2026-01-01 00:00:00','{\"a\":\"b\"}')"#,
            "ALTER TABLE `cars` ADD PRIMARY KEY (`id`), ADD KEY `search` (`plate`(20)), ADD UNIQUE KEY `uniq` (`plate`)",
            "ALTER TABLE `cars` MODIFY `id` int(11) NOT NULL AUTO_INCREMENT, AUTO_INCREMENT=12",
        ];
        let mut planner = Plan::default();
        for (i, s) in statements.iter().enumerate() {
            planner.observe(s, i + 1).unwrap();
        }
        assert!(planner.folded("CARS"));
        let db = rusqlite::Connection::open_in_memory().unwrap();
        for (i, s) in statements.iter().enumerate() {
            let rewritten = planner.rewrite(s).unwrap();
            if i >= 3 {
                assert!(rewritten.is_none());
                continue;
            }
            let (out, extra) = plan_import(&rewritten.unwrap()).unwrap();
            if i == 1 {
                assert_eq!(out.len(), 3);
                assert_eq!(extra.seed, Some(("cars".into(), 12)));
                assert!(out[0].contains("TINYINT(1)") && out[0].contains("DATETIME TEXT"));
            }
            for part in out {
                db.execute(&part, []).unwrap();
            }
        }
        let row: (String, String) = db
            .query_row("SELECT plate,tags FROM cars WHERE id=4", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row, ("it's; ok".into(), r#"{"a":"b"}"#.into()));
    }

    #[test]
    fn unsupported_changes_are_not_eaten() {
        let create = "CREATE TABLE t (id INT NOT NULL, x TEXT)";
        for change in [
            "ALTER TABLE x ADD PRIMARY KEY(id)",
            "ALTER TABLE t MODIFY id BIGINT NOT NULL AUTO_INCREMENT",
            "ALTER TABLE t MODIFY id INT AUTO_INCREMENT",
            "ALTER TABLE t ADD UNIQUE KEY k (x(4))",
            "ALTER TABLE t ADD PRIMARY KEY(id), DROP COLUMN x",
            "ALTER TABLE t ADD KEY k(x) EXTRA",
            "ALTER TABLE t AUTO_INCREMENT=-1",
        ] {
            let mut plan = Plan::default();
            plan.observe(create, 1).unwrap();
            assert!(
                plan.observe(change, 2).is_err() || plan.rewrite(create).is_err(),
                "{change}"
            );
        }
        let mut plan = Plan::default();
        plan.observe(create, 1).unwrap();
        let normal = "ALTER TABLE t ADD COLUMN city TEXT";
        assert!(plan.observe(normal, 2).is_err());
        assert!(plan.observe("ALTER TABLE t DROP COLUMN id", 3).is_err());
    }
}
