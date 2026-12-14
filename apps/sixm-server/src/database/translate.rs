//! MySQL spelling compatibility only. SQLite still prepares and authorizes every
//! statement. The caller executes generated indexes in the same transaction.
type ResultOf<T> = Result<T, String>;

pub(super) fn at(tokens: &[&str], position: usize, words: &[&str]) -> bool {
    tokens
        .get(position..position + words.len())
        .is_some_and(|part| {
            part.iter()
                .zip(words)
                .all(|(token, word)| token.eq_ignore_ascii_case(word))
        })
}

fn lex(sql: &str) -> ResultOf<Vec<&str>> {
    tokenize(sql, false)
}
pub(super) fn tokenize(sql: &str, dump: bool) -> ResultOf<Vec<&str>> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    let mut depth = 0usize;
    while index < bytes.len() {
        let start = index;
        let byte = bytes[index];
        index += 1;
        match byte {
            c if c.is_ascii_whitespace() => continue,
            b'#' | b'-' if byte == b'#' || bytes.get(index) == Some(&b'-') => {
                if byte == b'-'
                    && bytes
                        .get(index + 1)
                        .is_some_and(|c| !c.is_ascii_whitespace())
                {
                    return Err("separate subtraction signs with spaces".into());
                }
                while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
                    index += 1;
                }
                continue;
            }
            b'/' if bytes.get(index) == Some(&b'*') => {
                if bytes.get(index + 1) == Some(&b'!') {
                    return Err("expand version comments first".into());
                }
                index += 1;
                index += sql[index..].find("*/").ok_or("close the comment")? + 2;
                continue;
            }
            b'\'' | b'"' | 96 => loop {
                let current = *bytes.get(index).ok_or("close the quoted value")?;
                index += 1;
                if current == b'\\' && byte != 96 {
                    match bytes.get(index) {
                        Some(b'0') => return Err("NUL escape is not supported".into()),
                        Some(b'\'' | b'"' | b'\\' | b'n' | b'r' | b't' | b'%' | b'_') => index += 1,
                        _ => return Err("unsupported MySQL string escape; bind a value".into()),
                    }
                    continue;
                }
                if current == byte {
                    if bytes.get(index) != Some(&byte) {
                        break;
                    }
                    index += 1;
                }
            },
            b'(' => {
                depth += 1;
                if depth > 64 {
                    return Err("reduce nesting".into());
                }
            }
            b')' => depth = depth.checked_sub(1).ok_or("unmatched parenthesis")?,
            b';' => {
                if depth != 0 {
                    return Err("one statement per call".into());
                }
            }
            b'0'..=b'9' | b'.'
                if byte != b'.' || bytes.get(index).is_some_and(u8::is_ascii_digit) =>
            {
                while bytes
                    .get(index)
                    .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
                {
                    index += 1;
                }
                if matches!(bytes.get(index), Some(b'e' | b'E')) {
                    index += 1;
                    if matches!(bytes.get(index), Some(b'+' | b'-')) {
                        index += 1;
                    }
                    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                        index += 1;
                    }
                }
            }
            b'@' | b':' | b'$' | b'?' | b'_' | b'a'..=b'z' | b'A'..=b'Z' | 128..=255 => {
                while bytes.get(index).is_some_and(|b| {
                    b.is_ascii_alphanumeric() || *b >= 128 || matches!(*b, b'_' | b'$')
                }) {
                    index += 1;
                }
            }
            _ => {
                for operator in [
                    "<=>", "->>", "->", "<=", ">=", "!=", "<>", "<<", ">>", "||", "&&", ":=",
                ] {
                    if sql[start..].starts_with(operator) {
                        if matches!(operator, "<=>" | "||" | "&&" | ":=") {
                            return Err("use IS, OR, AND or explicit assignment".into());
                        }
                        index = start + operator.len();
                        break;
                    }
                }
            }
        }
        if !dump && tokens.last() == Some(&";") {
            return Err("one statement per call".into());
        }
        if tokens.len() >= 1 << 20 {
            return Err("split statement: over one million tokens".into());
        }
        tokens.push(&sql[start..index]);
    }
    if !dump && tokens.last() == Some(&";") {
        tokens.pop();
    }
    if tokens.is_empty() || depth != 0 {
        return Err("provide one balanced statement".into());
    }
    Ok(tokens)
}

pub(super) fn close(tokens: &[&str], start: usize) -> ResultOf<usize> {
    if !at(tokens, start, &["("]) {
        return Err("expected parenthesized list".into());
    }
    let mut depth = 0;
    for (position, token) in tokens.iter().enumerate().skip(start) {
        match *token {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return Ok(position);
                }
            }
            _ => {}
        }
    }
    Err("unclosed list".into())
}

pub(super) fn parts<'a>(tokens: &'a [&'a str]) -> ResultOf<Vec<&'a [&'a str]>> {
    let mut items = Vec::new();
    let mut start = 0;
    let mut position = 0;
    while position < tokens.len() {
        match tokens[position] {
            "(" => position = close(tokens, position)?,
            "," => {
                items.push(&tokens[start..position]);
                start = position + 1;
            }
            _ => {}
        }
        position += 1;
    }
    items.push(&tokens[start..]);
    if items.iter().any(|item| item.is_empty()) {
        return Err("empty list item".into());
    }
    Ok(items)
}

pub(super) fn identifier(token: &str) -> ResultOf<&str> {
    let name = token
        .strip_prefix(char::from(96))
        .and_then(|s| s.strip_suffix(char::from(96)))
        .unwrap_or(token);
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("use a simple identifier".into());
    }
    Ok(name)
}

fn expression(tokens: &[&str], mut upsert: bool) -> ResultOf<String> {
    let mut output = Vec::new();
    let mut position = 0;
    while position < tokens.len() {
        let word = tokens[position].to_ascii_uppercase();
        if at(tokens, position, &["ON", "DUPLICATE", "KEY", "UPDATE"]) {
            output.push("ON CONFLICT DO UPDATE SET".to_string());
            upsert = true;
            position += 4;
            continue;
        }
        if position == 0 && at(tokens, 0, &["INSERT", "IGNORE", "INTO"]) {
            output.push("INSERT OR IGNORE INTO".into());
            position += 3;
            continue;
        }
        if at(tokens, position + 1, &["("])
            && (matches!(
                word.as_str(),
                "CURDATE"
                    | "CURRENT_DATE"
                    | "LAST_INSERT_ID"
                    | "JSON_UNQUOTE"
                    | "NOW"
                    | "CURRENT_TIMESTAMP"
                    | "UNIX_TIMESTAMP"
                    | "DATE_ADD"
                    | "DATE_SUB"
                    | "RAND"
                    | "CONCAT"
                    | "IF"
            ) || (upsert && word == "VALUES"))
        {
            let end = close(tokens, position + 1)?;
            let body = &tokens[position + 2..end];
            let replacement = match word.as_str() {
                "LAST_INSERT_ID" => return Err("use MySQL.insert for the inserted id".into()),
                "CURDATE" | "CURRENT_DATE" if body.is_empty() => "CURRENT_DATE".into(),
                "JSON_UNQUOTE" => {
                    if parts(body)?.len() != 1 {
                        return Err("JSON_UNQUOTE needs one value".into());
                    }
                    // json_extract already removes the JSON quotes on a text scalar.
                    let arg = expression(body, upsert)?;
                    if at(body, 0, &["JSON_EXTRACT", "("]) && close(body, 1)? + 1 == body.len() {
                        format!("CAST(({arg}) AS TEXT)")
                    } else {
                        format!(
                            "(SELECT CASE WHEN json_valid(v) THEN CASE WHEN json_type(v)='text' THEN json_extract(v,'$') ELSE CAST(v AS TEXT) END ELSE CAST(v AS TEXT) END FROM (SELECT ({arg}) AS v))"
                        )
                    }
                }
                "NOW" | "CURRENT_TIMESTAMP" if body.is_empty() => "CURRENT_TIMESTAMP".into(),
                "UNIX_TIMESTAMP" => format!("unixepoch({})", expression(body, upsert)?),
                "RAND" if body.is_empty() => {
                    "((random() & 9007199254740991) / 9007199254740992.0)".into()
                }
                "IF" => format!("iif({})", expression(body, upsert)?),
                "VALUES" if body.len() == 1 => format!("excluded.{}", body[0]),
                "CONCAT" => {
                    // SQLite concat() skips NULL, MySQL propagates it.
                    let args = parts(body)?
                        .into_iter()
                        .map(|item| expression(item, upsert))
                        .collect::<ResultOf<Vec<_>>>()?;
                    format!("(CAST(({}) AS TEXT))", args.join(") || ("))
                }
                "DATE_ADD" | "DATE_SUB" => {
                    let args = parts(body)?;
                    if args.len() != 2 || args[1].len() != 3 || !at(args[1], 0, &["INTERVAL"]) {
                        return Err("use datetime(value, modifier)".into());
                    }
                    let unit = args[1][2].to_ascii_lowercase();
                    if !matches!(
                        unit.as_str(),
                        "second" | "minute" | "hour" | "day" | "month" | "year"
                    ) {
                        return Err("use a supported datetime modifier".into());
                    }
                    let sign = if word == "DATE_SUB" { "-" } else { "" };
                    let floor = if matches!(unit.as_str(), "month" | "year") {
                        ", 'floor'"
                    } else {
                        ""
                    };
                    format!(
                        "datetime({}, ({}({})) || ' {}'{})",
                        expression(args[0], upsert)?,
                        sign,
                        args[1][1],
                        unit,
                        floor
                    )
                }
                _ => return Err("use SQLite timestamp or random functions".into()),
            };
            output.push(replacement);
            position = end + 1;
        } else {
            output.push(tokens[position].to_string());
            position += 1;
        }
    }
    Ok(output.join(" "))
}

fn column(tokens: &[&str], meta: &mut Extras) -> ResultOf<String> {
    let name = tokens[0];
    let kind = tokens
        .get(1)
        .ok_or("give the column a type")?
        .to_ascii_uppercase();
    let mut position = 2;
    let options = if at(tokens, position, &["("]) {
        let end = close(tokens, position)?;
        let options = &tokens[position + 1..end];
        position = end + 1;
        options
    } else {
        &tokens[0..0]
    };
    let mut definition = match kind.as_str() {
        "TINYINT" if options == ["1"] => "TINYINT(1)".into(),
        "DATETIME" | "TIMESTAMP" => format!("{kind} TEXT"),
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "MEDIUMINT" | "TINYINT" => {
            "INTEGER".to_string()
        }
        "VARCHAR" | "CHAR" | "TEXT" | "LONGTEXT" | "MEDIUMTEXT" | "TINYTEXT" | "DATE" | "JSON" => {
            "TEXT COLLATE NOCASE".into()
        }
        "ENUM" => {
            if !parts(options)?
                .iter()
                .all(|item| item.len() == 1 && item[0].starts_with('\''))
            {
                return Err("use ENUM with literal choices".into());
            }
            format!(
                "TEXT COLLATE NOCASE CHECK ({name} IN ({}))",
                options.join(" ")
            )
        }
        "DECIMAL" | "NUMERIC" => "NUMERIC".into(),
        "FLOAT" | "DOUBLE" | "REAL" => "REAL".into(),
        "BOOL" | "BOOLEAN" => "BOOLEAN".into(),
        _ => return Err("use INTEGER, TEXT, REAL or NUMERIC".into()),
    };
    if kind != "ENUM"
        && options
            .iter()
            .any(|word| *word != "," && word.parse::<u32>().is_err())
    {
        return Err("use a numeric column width".into());
    }
    let mut extra = Vec::new();
    let mut automatic = false;
    let mut primary = false;
    while position < tokens.len() {
        let word = tokens[position].to_ascii_uppercase();
        match word.as_str() {
            "UNSIGNED"
                if matches!(
                    definition.as_str(),
                    "INTEGER" | "NUMERIC" | "REAL" | "TINYINT(1)" | "BOOLEAN"
                ) =>
            {
                definition.push_str(&format!(" CHECK ({name} >= 0)"))
            }
            "AUTO_INCREMENT" => automatic = true,
            "PRIMARY" if at(tokens, position, &["PRIMARY", "KEY"]) => {
                primary = true;
                position += 1;
            }
            "COMMENT"
                if tokens
                    .get(position + 1)
                    .is_some_and(|s| s.starts_with('\'')) =>
            {
                position += 1
            }
            "COLLATE" | "CHARSET" | "CHARACTER" => {
                if word == "CHARACTER" && at(tokens, position + 1, &["SET"]) {
                    position += 1;
                }
                if at(tokens, position + 1, &["="]) {
                    position += 1;
                }
                let option = tokens
                    .get(position + 1)
                    .ok_or("missing collation")?
                    .trim_matches(char::from(39))
                    .to_ascii_lowercase();
                if option == "binary" || option.ends_with("_bin") {
                    definition = definition.replace("COLLATE NOCASE", "COLLATE BINARY");
                } else if option != "nocase"
                    && !option.ends_with("_ci")
                    && !matches!(option.as_str(), "utf8" | "utf8mb4" | "latin1")
                {
                    return Err("use a supported UTF-8 collation".into());
                }
                position += 1;
            }
            "ON" if at(tokens, position, &["ON", "UPDATE"]) => {
                if !at(tokens, position + 2, &["CURRENT_TIMESTAMP"]) {
                    return Err("set updated time in UPDATE explicitly".into());
                }
                position += 2;
                if at(tokens, position + 1, &["("]) {
                    if !at(tokens, position + 1, &["(", ")"]) {
                        return Err("use CURRENT_TIMESTAMP without precision".into());
                    }
                    position += 2;
                }
                meta.notice = true;
            }
            "(" => {
                let end = close(tokens, position)?;
                extra.extend_from_slice(&tokens[position..=end]);
                position = end;
            }
            _ => extra.push(tokens[position]),
        }
        position += 1;
    }
    if automatic && !(primary && definition.starts_with("INTEGER")) {
        return Err("use a single INTEGER PRIMARY KEY for AUTO_INCREMENT".into());
    }
    if !automatic && definition.starts_with("INTEGER") {
        // Spelled INTEGER, a key with no value would get a number of its own,
        // and the row would be somebody else's. Only a counter may do that.
        definition.replace_range(.."INTEGER".len(), "INT");
    }
    let key = if automatic {
        " PRIMARY KEY AUTOINCREMENT"
    } else if primary {
        // MySQL's keys are never empty, SQLite's may be.
        " PRIMARY KEY NOT NULL"
    } else {
        ""
    };
    Ok(format!(
        "{name} {definition}{key} {}",
        expression(&extra, false)?
    ))
}

fn index_name(table: &str, key: &str) -> ResultOf<String> {
    let table = identifier(table)?;
    let key = identifier(key)?;
    Ok(format!("mysql_{}_{}_{}", table.len(), table, key))
}

fn create(tokens: &[&str], meta: &mut Extras) -> ResultOf<Vec<String>> {
    let conditional = at(tokens, 2, &["IF", "NOT", "EXISTS"]);
    let position = if conditional { 5 } else { 2 };
    let table = *tokens.get(position).ok_or("missing table")?;
    let end = close(tokens, position + 1)?;
    let fields = parts(&tokens[position + 2..end])?;
    let auto: Vec<_> = fields
        .iter()
        .filter(|item| {
            item.iter()
                .any(|w| w.eq_ignore_ascii_case("AUTO_INCREMENT"))
        })
        .map(|item| item[0])
        .collect();
    if auto.len() > 1 {
        return Err("only one AUTO_INCREMENT allowed".into());
    }
    let mut definitions = Vec::new();
    let mut indexes = Vec::new();
    // Bound expansion while building the list, before the transaction-wide limit.
    let mut remaining = 1usize << 20;
    let mut merged = false;
    for field in fields {
        if at(field, 0, &["FULLTEXT"]) {
            return Err("full text index isn't there, leave the line out".into());
        }
        let field = if at(field, 0, &["PRIMARY", "KEY"])
            && field.len() >= 5
            && at(field, field.len() - 2, &["USING", "BTREE"])
        {
            &field[..field.len() - 2]
        } else {
            field
        };
        if at(field, 0, &["PRIMARY", "KEY"]) && !auto.is_empty() {
            let last = close(field, 2)?;
            if merged || last + 1 != field.len() {
                return Err("use one plain primary key".into());
            }
            merged = true;
            let counter = identifier(auto[0])?;
            let columns = parts(&field[3..last])?;
            if columns.len() != 1 || !identifier(columns[0][0])?.eq_ignore_ascii_case(counter) {
                // A key of its own next to a counting column, like QBCore's players.
                // Only SQLite's primary key can count, so the counter gets that place
                // and the declared key stays what it means: unique and never empty.
                definitions.push(format!("UNIQUE ({})", indexed(&field[3..last], true)?));
                for item in columns {
                    if !identifier(item[0])?.eq_ignore_ascii_case(counter) {
                        definitions.push(format!("CHECK ({} IS NOT NULL)", item[0]));
                    }
                }
            }
            continue;
        }
        let unique = usize::from(at(field, 0, &["UNIQUE"]));
        if at(field, unique, &["KEY"]) || at(field, unique, &["INDEX"]) {
            let key = field.get(unique + 1).ok_or("name the index")?;
            let key = index_name(table, key)?;
            let start = unique + 2;
            let last = close(field, start)?;
            if last + 1 != field.len()
                && !(last + 3 == field.len() && at(field, last + 1, &["USING", "BTREE"]))
            {
                return Err("use a plain index".into());
            }
            let columns = indexed(&field[start + 1..last], unique == 1)?;
            let guard = if conditional { "IF NOT EXISTS " } else { "" };
            let modifier = if unique == 1 { "UNIQUE " } else { "" };
            let generated = format!("CREATE {modifier}INDEX {guard}{key} ON {table} ({columns})");
            remaining = remaining
                .checked_sub(generated.len())
                .ok_or("split indexes into smaller calls")?;
            indexes.push(generated);
        } else if ["PRIMARY", "UNIQUE", "FOREIGN", "CONSTRAINT", "CHECK"]
            .iter()
            .any(|word| at(field, 0, &[word]))
        {
            definitions.push(expression(field, false)?);
            let named = if at(field, 0, &["CONSTRAINT"]) { 2 } else { 0 };
            if at(field, named, &["PRIMARY", "KEY"]) {
                let last = close(field, named + 2)?;
                for item in parts(&field[named + 3..last])? {
                    definitions.push(format!("CHECK ({} IS NOT NULL)", item[0]));
                }
            }
        } else {
            let mut body = field.to_vec();
            if auto.first() == Some(&field[0])
                && !field.windows(2).any(|w| at(w, 0, &["PRIMARY", "KEY"]))
            {
                if !tokens.windows(2).any(|w| at(w, 0, &["PRIMARY", "KEY"])) {
                    return Err("declare the AUTO_INCREMENT field PRIMARY KEY".into());
                }
                body.extend(["PRIMARY", "KEY"]);
            }
            definitions.push(column(&body, meta)?);
        }
    }
    let mut cursor = end + 1;
    while cursor < tokens.len() {
        if at(tokens, cursor, &["DEFAULT"]) {
            cursor += 1;
        }
        let option = tokens
            .get(cursor)
            .ok_or("incomplete table option")?
            .to_ascii_uppercase();
        cursor += 1;
        if option == "CHARACTER" && at(tokens, cursor, &["SET"]) {
            cursor += 1;
        }
        if at(tokens, cursor, &["="]) {
            cursor += 1;
        }
        let value = tokens
            .get(cursor)
            .ok_or("incomplete table option")?
            .to_ascii_lowercase();
        let value = value
            .strip_prefix(char::from(39))
            .and_then(|inner| inner.strip_suffix(char::from(39)))
            .unwrap_or(&value);
        match option.as_str() {
            "ROW_FORMAT"
                if matches!(
                    value,
                    "default" | "dynamic" | "compact" | "fixed" | "redundant" | "compressed"
                ) =>
            {
                ()
            }
            "AUTO_INCREMENT" => {
                let n = value
                    .parse::<i64>()
                    .map_err(|_| "invalid AUTO_INCREMENT start")?;
                if n < 1 || auto.is_empty() || meta.seed.is_some() {
                    return Err("give one positive start for an AUTO_INCREMENT column".into());
                }
                meta.seed = Some((identifier(table)?.to_owned(), n));
            }
            "ENGINE" if matches!(value, "innodb" | "myisam") => (),
            "CHARSET" | "CHARACTER" if matches!(value, "utf8" | "utf8mb4" | "latin1") => (),
            "COLLATE" if value.ends_with("_ci") => (),
            "COMMENT" if tokens[cursor].starts_with('\'') => (),
            _ => return Err("remove unsupported table options".into()),
        }
        cursor += 1;
    }
    let table_sql = format!(
        "{} ({})",
        tokens[..=position].join(" "),
        definitions.join(", ")
    );
    indexes.insert(0, table_sql);
    Ok(indexes)
}

pub(super) fn conditional_table(sql: &str) -> ResultOf<Option<&str>> {
    let tokens = lex(sql)?;
    if at(&tokens, 0, &["CREATE", "TABLE", "IF", "NOT", "EXISTS"]) {
        return Ok(Some(identifier(*tokens.get(5).ok_or("missing table")?)?));
    }
    Ok(None)
}
fn indexed(tokens: &[&str], unique: bool) -> ResultOf<String> {
    let mut result = Vec::new();
    for item in parts(tokens)? {
        identifier(item[0])?;
        let mut offset = 1;
        if at(item, 1, &["("]) {
            if unique {
                return Err("remove prefix lengths from UNIQUE indexes".into());
            }
            if !at(item, 3, &[")"]) || item[2].parse::<u32>().unwrap_or(0) == 0 {
                return Err("use a positive index prefix".into());
            }
            offset = 4;
        }
        let direction = &item[offset..];
        if !direction.is_empty()
            && !(direction.len() == 1
                && (at(direction, 0, &["ASC"]) || at(direction, 0, &["DESC"])))
        {
            return Err("use plain indexed columns".into());
        }
        let mut name = item[0].to_string();
        if let Some(order) = direction.first() {
            name.push(' ');
            name.push_str(order);
        }
        result.push(name);
    }
    Ok(result.join(", "))
}

fn alter(tokens: &[&str], meta: &mut Extras) -> ResultOf<Vec<String>> {
    let table = *tokens.get(2).ok_or("missing ALTER table")?;
    let name = identifier(table)?;
    let changes = parts(&tokens[3..])?;
    if changes.len() > 64 || name.len() > 255 {
        return Err("split ALTER TABLE into smaller calls".into());
    }
    let mut output = Vec::new();
    for change in &changes {
        let mut guard = None;
        let body = if at(change, 0, &["ADD"]) {
            let mut start = 1 + usize::from(at(change, 1, &["COLUMN"]));
            let conditional = at(change, start, &["IF", "NOT", "EXISTS"]);
            if conditional {
                start += 3;
            }
            let field = *change.get(start).ok_or("name the added column")?;
            let field_name = identifier(field)?;
            if conditional {
                guard = Some((name.into(), field_name.into()));
            }
            format!("ADD COLUMN {}", column(&change[start..], meta)?)
        } else if at(change, 0, &["DROP", "COLUMN"])
            || at(change, 0, &["RENAME", "COLUMN"])
            || (changes.len() == 1 && at(change, 0, &["RENAME", "TO"]))
        {
            change.join(" ")
        } else if at(change, 0, &["DROP"]) && change.len() == 2 {
            identifier(change[1])?;
            format!("DROP COLUMN {}", change[1])
        } else {
            return Err("use ADD, DROP or RENAME COLUMN; rebuild for MODIFY or CHANGE".into());
        };
        meta.add.push(guard);
        output.push(format!("ALTER TABLE {table} {body}"));
    }
    Ok(output)
}

// Find only top-level keywords; nested SELECTs may have their own clauses.
fn find(tokens: &[&str], words: &[&str]) -> ResultOf<Option<usize>> {
    let mut i = 0;
    while i < tokens.len() {
        if at(tokens, i, words) {
            return Ok(Some(i));
        }
        if tokens[i] == "(" {
            i = close(tokens, i)?;
        }
        i += 1;
    }
    Ok(None)
}

fn insert_set(tokens: &[&str], table: usize) -> ResultOf<Vec<String>> {
    identifier(tokens[table])?;
    let end = find(tokens, &["ON", "DUPLICATE", "KEY", "UPDATE"])?.unwrap_or(tokens.len());
    if end <= table + 2 {
        return Err("use INSERT SET column=value".into());
    }
    let mut fields = Vec::new();
    let mut values = Vec::new();
    for pair in parts(&tokens[table + 2..end])? {
        if pair.len() < 3 || pair[1] != "=" {
            return Err("use INSERT SET column=value".into());
        }
        identifier(pair[0])?;
        fields.push(pair[0]);
        values.push(expression(&pair[2..], false)?);
    }
    Ok(vec![format!(
        "{} ({}) VALUES ({}) {}",
        expression(&tokens[..=table], false)?,
        fields.join(", "),
        values.join(", "),
        expression(&tokens[end..], false)?
    )])
}

fn limited(tokens: &[&str], meta: &mut Extras) -> ResultOf<Vec<String>> {
    let Some(limit) = find(tokens, &["LIMIT"])? else {
        return Ok(vec![expression(tokens, false)?]);
    };
    let update = at(tokens, 0, &["UPDATE"]);
    let target = if update { 1 } else { 2 };
    let start = target + 1;
    if limit < start
        || (update && !at(tokens, start, &["SET"]))
        || (!update && !at(tokens, 1, &["FROM"]))
    {
        return Err("LIMIT needs one table without aliases or joins".into());
    }
    let table = tokens[target];
    meta.rowid = Some(identifier(table)?.to_owned());
    let body = &tokens[start..limit];
    for keyword in [
        "FROM",
        "JOIN",
        "RETURNING",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "LIMIT",
    ] {
        if find(body, &[keyword])?.is_some() {
            return Err("LIMIT needs a single-table change".into());
        }
    }
    let order = find(body, &["ORDER", "BY"])?.unwrap_or(body.len());
    let split = find(body, &["WHERE"])?.unwrap_or(order);
    if split > order || (!update && split != 0) || (update && split < 4) {
        return Err("use a simple WHERE and ORDER BY before LIMIT".into());
    }
    // Preserve bind order: SET, WHERE, ORDER BY, LIMIT. A negative SQLite
    // limit means all rows, so invalid bound values must raise an error.
    let count = match &tokens[limit + 1..] {
        [arg] if arg.parse::<i64>().is_ok() => arg.to_string(),
        [arg] if *arg == "?" || arg.starts_with(['@', ':', '$']) => {
            format!(
                "(SELECT CASE WHEN typeof(n) IN ('integer','real') AND n>=0 AND n=CAST(n AS INTEGER) THEN CAST(n AS INTEGER) ELSE 'invalid limit' END FROM (SELECT {arg} AS n))"
            )
        }
        _ => return Err("use LIMIT with one nonnegative integer".into()),
    };
    Ok(vec![format!(
        "{} WHERE rowid IN (SELECT rowid FROM {table} {} LIMIT {count})",
        expression(&tokens[..start + split], false)?,
        expression(&body[split..], false)?
    )])
}

#[derive(Default)]
pub(super) struct Extras {
    pub(super) add: Vec<Option<(String, String)>>,
    pub(super) truncate: Option<String>,
    pub(super) seed: Option<(String, i64)>,
    pub(super) notice: bool,
    pub(super) rowid: Option<String>,
}

pub(super) fn plan(sql: &str) -> ResultOf<(Vec<String>, Extras)> {
    bounded_plan(sql, 65536)
}

pub(super) fn plan_import(sql: &str) -> ResultOf<(Vec<String>, Extras)> {
    if sql.len() > 8 << 20 || sql.contains(char::from(0)) {
        return Err("oversized import".into());
    }
    let t = lex(sql)?;
    if at(&t, 0, &["INSERT"]) || at(&t, 0, &["REPLACE"]) {
        // A dump supplies rows, not queries, arbitrary expressions or functions.
        let ignore = at(&t, 0, &["INSERT", "IGNORE"]);
        let mut i = 1 + usize::from(ignore);
        if at(&t, i, &["INTO"]) {
            i += 1
        }
        let table = i;
        identifier(t.get(i).ok_or("expected table")?)?;
        i += 1;
        if at(&t, i, &["("]) {
            let end = close(&t, i)?;
            for key in t[i + 1..end].split(|tok| *tok == ",") {
                if key.len() != 1 {
                    return Err("expected column name".into());
                }
                identifier(key[0])?;
            }
            i = end + 1;
        }
        if !at(&t, i, &["VALUES"]) {
            return Err("export literal VALUES only".into());
        }
        i += 1;
        loop {
            let end = close(&t, i)?;
            for item in t[i + 1..end].split(|tok| *tok == ",") {
                let number = |s: &str| s.parse::<f64>().is_ok_and(f64::is_finite);
                match item {
                    [x] if x.starts_with(['\'', '"'])
                        || number(x)
                        || matches!(x.to_ascii_uppercase().as_str(), "TRUE" | "FALSE" | "NULL") =>
                    {
                        ()
                    }
                    ["-" | "+", x] if number(x) => (),
                    _ => return Err("expected a literal value".into()),
                }
            }
            if end + 1 == t.len() {
                break;
            }
            if !at(&t, end + 1, &[","]) {
                return Err("unexpected text after VALUES".into());
            }
            i = end + 2;
        }
        // Extended rows can have hundreds of thousands of punctuation tokens.
        // Emit directly into one buffer rather than allocating a String for each token.
        let mut out = String::with_capacity(sql.len());
        out.push_str(if ignore {
            "INSERT OR IGNORE INTO"
        } else if at(&t, 0, &["INSERT"]) {
            "INSERT INTO"
        } else {
            "REPLACE INTO"
        });
        for token in &t[table..] {
            out.push(' ');
            out.push_str(literal(token)?.as_ref());
        }
        return Ok((vec![out], Extras::default()));
    }
    if t.len() > 131072 {
        return Err("split oversized table definition".into());
    }
    drop(t);
    bounded_plan(sql, 8 << 20)
}

fn bounded_plan(sql: &str, cap: usize) -> ResultOf<(Vec<String>, Extras)> {
    if sql.len() > cap || sql.contains(char::from(0)) {
        return Err("invalid or oversized SQL".into());
    }
    let mut result = Extras::default();
    let statements = lower(sql, &mut result)?;
    result.add.resize(statements.len(), None);
    Ok((statements, result))
}
#[cfg(test)]
fn translate(sql: &str) -> ResultOf<Vec<String>> {
    plan(sql).map(|(sql, _)| sql)
}
#[cfg(test)]
fn extras(sql: &str) -> ResultOf<Extras> {
    plan(sql).map(|(_, extras)| extras)
}

// Tokenize before decoding: an escaped quote must never end its token.
// Single-quote for SQLite, which does not decode backslash escapes.
fn literal(token: &str) -> ResultOf<std::borrow::Cow<'_, str>> {
    if !token.starts_with(['"', '\'']) || (token.starts_with('\'') && !token.contains('\\')) {
        return Ok(std::borrow::Cow::Borrowed(token));
    }
    let delimiter = char::from(token.as_bytes()[0]);
    let mut chars = token[1..token.len() - 1].chars();
    let mut text = String::from("'");
    while let Some(c) = chars.next() {
        let value = if c == delimiter {
            if chars.next() != Some(delimiter) {
                return Err("unpaired string delimiter".into());
            }
            c
        } else if c == '\\' {
            match chars.next() {
                Some(v @ ('\'' | '"' | '\\')) => v,
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                // Outside a LIKE pattern, MySQL keeps the slash itself.
                Some(v @ ('%' | '_')) => {
                    text.push('\\');
                    v
                }
                _ => return Err("unsupported MySQL string escape".into()),
            }
        } else {
            c
        };
        if value == '\'' {
            text.push('\'');
        }
        text.push(value);
    }
    text.push('\'');
    Ok(std::borrow::Cow::Owned(text))
}

fn lower(sql: &str, meta: &mut Extras) -> ResultOf<Vec<String>> {
    let raw = lex(sql)?;
    let mut normalized = Vec::with_capacity(raw.len());
    for (i, &token) in raw.iter().enumerate() {
        normalized.push(literal(token)?);
        if token.eq_ignore_ascii_case("LIKE") && i + 1 < raw.len() {
            let pattern = raw[i + 1];
            if pattern.starts_with(['\'', '"'])
                && pattern.contains('\\')
                && at(&raw, i + 2, &["COLLATE"])
            {
                return Err("use explicit ESCAPE with a collated pattern".into());
            }
            if at(&raw, i + 1, &["("]) || at(&raw, i + 2, &["("]) {
                let start = if raw[i + 1] == "(" { i + 1 } else { i + 2 };
                let end = close(&raw, start)?;
                if !at(&raw, end + 1, &["ESCAPE"])
                    && raw[start + 1..end].iter().any(|s| s.contains('\\'))
                {
                    return Err("use explicit ESCAPE with a computed pattern".into());
                }
            }
        }
        if i > 0
            && at(&raw, i - 1, &["LIKE"])
            && token.starts_with(['\'', '"'])
            && token.contains('\\')
            && !at(&raw, i + 1, &["ESCAPE"])
        {
            normalized.push(std::borrow::Cow::Borrowed("ESCAPE '\\'"));
        }
    }
    let mut tokens: Vec<&str> = normalized.iter().map(|token| token.as_ref()).collect();
    let prefix = tokens
        .iter()
        .take(2)
        .filter(|s| s.bytes().all(|b| b.is_ascii_alphabetic()))
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let translated = (|| -> ResultOf<Vec<String>> {
        if at(&tokens, 0, &["CREATE", "TABLE"]) {
            return create(&tokens, meta);
        }
        if at(&tokens, 0, &["ALTER", "TABLE"]) {
            return alter(&tokens, meta);
        }
        if at(&tokens, 0, &["TRUNCATE"]) {
            let i = if at(&tokens, 1, &["TABLE"]) { 2 } else { 1 };
            if tokens.len() != i + 1 {
                return Err("use TRUNCATE TABLE name".into());
            }
            meta.truncate = Some(identifier(tokens[i])?.to_owned());
            return Ok(vec![format!("DELETE FROM {}", tokens[i])]);
        }
        if at(&tokens, 0, &["UPDATE"]) || at(&tokens, 0, &["DELETE"]) {
            return limited(&tokens, meta);
        }
        if at(&tokens, 0, &["INSERT"]) {
            let table = if at(&tokens, 1, &["IGNORE", "INTO"]) {
                3
            } else {
                2
            };
            if at(&tokens, table - 1, &["INTO"]) && at(&tokens, table + 1, &["SET"]) {
                return insert_set(&tokens, table);
            }
        }
        if at(&tokens, 0, &["CREATE", "FULLTEXT"]) {
            return Err("full text index isn't there, leave the line out".into());
        }
        if at(&tokens, 0, &["CREATE", "INDEX"]) || at(&tokens, 0, &["CREATE", "UNIQUE", "INDEX"]) {
            if let Some(i) = tokens
                .windows(2)
                .position(|w| at(w, 0, &["USING", "BTREE"]))
            {
                tokens.drain(i..i + 2);
            }
            let key = 2 + usize::from(at(&tokens, 1, &["UNIQUE"]));
            let key = key
                + if at(&tokens, key, &["IF", "NOT", "EXISTS"]) {
                    3
                } else {
                    0
                };
            if !at(&tokens, key + 1, &["ON"]) || tokens.len() <= key + 2 {
                return Err("use CREATE INDEX name ON table (...)".into());
            }
            let end = close(&tokens, key + 3)?;
            if end + 1 != tokens.len() {
                return Err("use a plain index".into());
            }
            let columns = indexed(&tokens[key + 4..end], at(&tokens, 1, &["UNIQUE"]))?;
            return Ok(vec![format!(
                "{} {} ON {} ({columns})",
                tokens[..key].join(" "),
                index_name(tokens[key + 2], tokens[key])?,
                tokens[key + 2]
            )]);
        }
        if at(&tokens, 0, &["DROP", "INDEX"]) && tokens.len() == 5 && at(&tokens, 3, &["ON"]) {
            return Ok(vec![format!(
                "DROP INDEX {}",
                index_name(tokens[4], tokens[2])?
            )]);
        }
        Ok(vec![expression(&tokens, false)?])
    })();
    translated.map_err(|why| format!("{prefix}: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quoted_text_is_not_sql() {
        assert_eq!(
            translate("SELECT 'NOW(); ''RAND()''' /* NOW() */ , NOW(); -- end").unwrap()[0],
            "SELECT 'NOW(); ''RAND()''' , CURRENT_TIMESTAMP"
        );
        assert!(translate("SELECT 1; SELECT 2").is_err());
        assert!(translate("SELECT 'unterminated").is_err());
    }
    #[test]
    fn table_and_upsert() {
        let database = rusqlite::Connection::open_in_memory().unwrap();
        let statements=translate("CREATE TABLE IF NOT EXISTS notes (id INT(11) UNSIGNED NOT NULL AUTO_INCREMENT, label VARCHAR(40) COMMENT 'a', PRIMARY KEY(id), UNIQUE KEY note_label (label)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4").unwrap();
        assert_eq!(statements.len(), 2);
        for sql in statements {
            database.execute(&sql, []).unwrap();
        }
        let statement = translate(
            "INSERT INTO notes(label) VALUES (?) ON DUPLICATE KEY UPDATE label=VALUES(label)",
        )
        .unwrap();
        for label in ["One", "ONE"] {
            database.execute(&statement[0], [label]).unwrap();
        }
        assert_eq!(
            database
                .query_row("SELECT COUNT(*) FROM notes", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    #[test]
    fn double_quoted_values_never_become_columns() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute("CREATE TABLE t(owner TEXT)", []).unwrap();
        db.execute("INSERT INTO t VALUES(?)", ["wrong"]).unwrap();
        let sql = translate(r#"SELECT "owner", "it's ""fine""" FROM t"#).unwrap();
        let row: (String, String) = db
            .query_row(&sql[0], [], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!(row, ("owner".into(), "it's \"fine\"".into()));
    }
    #[test]
    fn no_silent_rebuild() {
        assert!(translate("ALTER TABLE notes CHANGE x y INT").is_err());
        assert!(
            translate("CREATE TABLE notes (label TEXT, UNIQUE KEY by_label (label(8)))").is_err()
        );
    }

    #[test]
    fn sqlite_executes_the_forms() {
        let database = rusqlite::Connection::open_in_memory().unwrap();
        for input in [
            "CREATE TABLE log (id BIGINT PRIMARY KEY AUTO_INCREMENT, owner TINYINT(1), kind ENUM('a','b'), body LONGTEXT, stamp DATETIME, created TIMESTAMP DEFAULT CURRENT_TIMESTAMP, fee DECIMAL(10,2), KEY by_owner(owner)) ENGINE=InnoDB CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='KEY'",
            "INSERT IGNORE INTO log(id,owner,kind,body,stamp,fee) VALUES (1,1,'a','x',NOW(),0.25)",
            "REPLACE INTO log(id,owner,kind,body,stamp,fee) VALUES (1,2,'b','y',CURRENT_TIMESTAMP(),2.50)",
            "ALTER TABLE log ADD COLUMN city VARCHAR(64) COLLATE utf8mb4_general_ci",
            "CREATE INDEX ix USING BTREE ON log(city)",
            "DROP INDEX ix ON log",
            "CREATE UNIQUE INDEX ix ON log(body) USING BTREE",
            "DROP INDEX by_owner ON log",
            "UPDATE log SET city=IF(owner=2,CONCAT(body,' City'),'no')",
        ] {
            for statement in translate(input).unwrap() {
                database
                    .execute(&statement, [])
                    .unwrap_or_else(|error| panic!("{statement}: {error}"));
            }
        }
        let literal = "it's `ENGINE=InnoDB`; -- no";
        for (query, wanted) in [
            ("SELECT 'it''s `ENGINE=InnoDB`; -- no' /* NOW() */", literal),
            ("SELECT IFNULL(NULL,city) FROM log LIMIT 0,1", "y City"),
            (
                "SELECT DATE_ADD('2024-01-31 12:00:00', INTERVAL 1 MONTH)",
                "2024-02-29 12:00:00",
            ),
            (
                "SELECT DATE_SUB('2024-01-01 00:00:00', INTERVAL 1 DAY)",
                "2023-12-31 00:00:00",
            ),
            ("SELECT typeof(UNIX_TIMESTAMP())", "integer"),
            ("SELECT typeof(RAND())", "real"),
            ("SELECT typeof(CONCAT(NULL,'x'))", "null"),
            ("SELECT body FROM `log` WHERE kind='B'", "y"),
        ] {
            let statement = translate(query).unwrap();
            let result = database
                .query_row(&statement[0], [], |row| row.get::<_, String>(0))
                .unwrap();
            assert_eq!(result, wanted);
        }
    }

    #[test]
    fn exported_tables_and_mutations() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let users = r#"CREATE TABLE IF NOT EXISTS `users` (
            `id` INT(11) UNSIGNED NOT NULL AUTO_INCREMENT,
            `name` VARCHAR(255) NOT NULL,
            `stored` TINYINT(1) UNSIGNED NOT NULL DEFAULT 0,
            `active` BOOLEAN DEFAULT TRUE,
            `prefs` LONGTEXT CHARACTER SET utf8mb4 COLLATE utf8mb4_bin DEFAULT '{}' CHECK (json_valid(`prefs`)),
            `stamp` TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP(),
            PRIMARY KEY (`id`) USING BTREE,
            UNIQUE KEY `by_name` (`name`) USING BTREE,
            KEY `by_prefix` (`name`(191), `active` DESC)
        ) ENGINE=InnoDB DEFAULT CHARSET='utf8mb4' COLLATE='utf8mb4_general_ci' AUTO_INCREMENT=15 ROW_FORMAT=DYNAMIC"#;
        let vehicles = r#"CREATE TABLE `vehicles` (
            `plate` VARCHAR(24) CHARACTER SET latin1 NOT NULL,
            `owner` VARCHAR(255) DEFAULT 'unknown',
            `paint` JSON DEFAULT '{}' CHECK (JSON_VALID(`paint`)),
            `stamp` DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (`plate`) USING BTREE,
            KEY `by_owner` (`owner`(191)) USING BTREE
        ) ENGINE=InnoDB CHARSET='latin1' COLLATE='latin1_general_ci' ROW_FORMAT=COMPACT"#;
        let info = extras(users).unwrap();
        assert!(info.notice);
        assert_eq!(info.seed, Some(("users".to_owned(), 15)));
        for ddl in [users, vehicles] {
            for sql in translate(ddl).unwrap() {
                db.execute(&sql, [])
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }
        for (table, field) in [("users", "name"), ("vehicles", "plate")] {
            let insert =
                translate(&format!("INSERT INTO {table} SET {field}=?, stamp=NOW()")).unwrap();
            for key in ["a", "b"] {
                db.execute(&insert[0], [key]).unwrap();
            }
            let update = translate(&format!(
                "UPDATE {table} SET {field}=? WHERE {field}<>? ORDER BY {field} DESC LIMIT 1"
            ))
            .unwrap();
            assert_eq!(db.execute(&update[0], ["c", "d"]).unwrap(), 1);
            let upsert = translate(&format!(
                "INSERT INTO {table} SET {field}=? ON DUPLICATE KEY UPDATE {field}=VALUES({field})"
            ))
            .unwrap();
            db.execute(&upsert[0], ["C"]).unwrap();
            let select = translate(&format!(
                "SELECT {field} FROM {table} ORDER BY {field} DESC"
            ))
            .unwrap();
            assert_eq!(
                db.query_row(&select[0], [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "C"
            );
            let delete =
                translate(&format!("DELETE FROM {table} WHERE {field}=? LIMIT ?")).unwrap();
            assert!(db.execute(&delete[0], rusqlite::params!["a", -1]).is_err());
            assert_eq!(
                db.execute(&delete[0], rusqlite::params!["a", 1.0]).unwrap(),
                1
            );
        }
        let alter = "ALTER TABLE users ADD COLUMN IF NOT EXISTS `city` VARCHAR(32), ADD score INT";
        assert_eq!(
            extras(alter).unwrap().add,
            vec![Some(("users".into(), "city".into())), None]
        );
        for sql in translate(alter).unwrap() {
            db.execute(&sql, []).unwrap();
        }
        let clear = "TRUNCATE TABLE `users`";
        assert_eq!(extras(clear).unwrap().truncate.as_deref(), Some("users"));
        assert_eq!(db.execute(&translate(clear).unwrap()[0], []).unwrap(), 1);
    }

    #[test]
    fn expression_and_limit_guards() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let sql=translate(r#"SELECT JSON_UNQUOTE(?), JSON_UNQUOTE(json_extract('{"x":"ok"}','$.x')), CURDATE()=CURRENT_DATE()"#).unwrap();
        let row: (String, String, bool) = db
            .query_row(&sql[0], ["\"hello\""], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(row, ("hello".into(), "ok".into(), true));
        assert_eq!(
            extras("DELETE FROM `t` LIMIT 1").unwrap().rowid.as_deref(),
            Some("t")
        );
        assert!(
            translate("SELECT LAST_INSERT_ID()")
                .unwrap_err()
                .contains("MySQL.insert")
        );
        assert!(
            translate("CREATE TABLE t(x TEXT,FULLTEXT KEY xname (x))")
                .unwrap_err()
                .contains("full text index")
        );
        for sql in [
            "UPDATE a JOIN b ON a.id=b.id SET a.x=3 LIMIT 1",
            "UPDATE a SET x=3 FROM b LIMIT 1",
            "DELETE FROM a JOIN b ON a.id=b.id LIMIT 1",
            "DELETE FROM a AS b LIMIT 1",
            "DELETE FROM a LIMIT -1",
            "UPDATE a SET x=3 LIMIT 1 OFFSET 2",
            "CREATE UNIQUE INDEX idx ON a(label(191))",
        ] {
            assert!(translate(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn mysql_escapes_are_decoded_once() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let raw = r#"SELECT '{\"k\":\"a;b\"}', 'it\'s ''fine''\\\n\r\t\%\_', "it\'s \"fine\"""#;
        let (a, b, c): (String, String, String) = db
            .query_row(&translate(raw).unwrap()[0], [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(a, r#"{"k":"a;b"}"#);
        assert_eq!(b, "it's 'fine'\\\n\r\t\\%\\_");
        assert_eq!(c, "it's \"fine\"");
        for (sql, result) in [
            (r"SELECT 'a%b' LIKE 'a\%b'", true),
            (r"SELECT 'axb' LIKE 'a\_b'", false),
            (r"SELECT 'axb' NOT LIKE 'a\%b'", true),
            (r"SELECT 'a_b' LIKE 'a\_b' ESCAPE '\\'", true),
        ] {
            assert_eq!(
                db.query_row(&translate(sql).unwrap()[0], [], |r| r.get::<_, bool>(0))
                    .unwrap(),
                result
            );
        }
        assert!(translate(r"SELECT '\0'").is_err());
        assert!(translate(r"SELECT 'x' LIKE CONCAT('x','\_')").is_err());
        assert!(translate(r"SELECT 'it\'s'; SELECT 2").is_err());
    }

    /// QBCore's players: citizenid is the key, id only counts.
    #[test]
    fn a_counter_beside_the_primary_key() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let sql = "CREATE TABLE IF NOT EXISTS `players` (
            `id` INT(11) NOT NULL AUTO_INCREMENT,
            `citizenid` VARCHAR(50) NOT NULL,
            `money` DECIMAL(10,2) UNSIGNED NOT NULL DEFAULT 0.00,
            PRIMARY KEY (`citizenid`),
            KEY `id` (`id`)
        ) ENGINE=InnoDB AUTO_INCREMENT=1";
        for sql in translate(sql).unwrap() {
            db.execute(&sql, []).unwrap();
        }
        let save = "INSERT INTO players (citizenid, money) VALUES (?, ?) ON DUPLICATE KEY UPDATE money = VALUES(money)";
        let save = &translate(save).unwrap()[0];
        for (who, money) in [("A", 5), ("B", 6), ("A", 7)] {
            db.execute(save, rusqlite::params![who, money]).unwrap();
        }
        let rows: String = db
            .query_row("SELECT group_concat(id || citizenid || money, ' ') FROM (SELECT * FROM players ORDER BY id)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, "1A7 2B6");
        assert!(db.execute("INSERT INTO players (citizenid) VALUES (NULL)", []).is_err());
        assert!(db.execute("INSERT INTO players (citizenid) VALUES ('A')", []).is_err());
        // Two columns as the key, one of them the counter.
        for sql in translate("CREATE TABLE logs (id INT AUTO_INCREMENT, day DATE, PRIMARY KEY (id, day))").unwrap() {
            db.execute(&sql, []).unwrap();
        }
        db.execute("INSERT INTO logs (day) VALUES ('2026-01-01')", []).unwrap();
        assert!(db.execute("INSERT INTO logs (day) VALUES (NULL)", []).is_err());
    }

    /// MySQL refuses an empty key; SQLite alone would keep the row, and the
    /// player would never be found again.
    #[test]
    fn a_primary_key_is_never_empty() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        for (table, sql) in [
            ("a", "CREATE TABLE a (who VARCHAR(60) PRIMARY KEY, n INT)"),
            ("b", "CREATE TABLE b (who VARCHAR(60), n INT, PRIMARY KEY (`who`))"),
            ("c", "CREATE TABLE c (who VARCHAR(60), n INT, CONSTRAINT k PRIMARY KEY (n, who))"),
        ] {
            for sql in translate(sql).unwrap() {
                db.execute(&sql, []).unwrap();
            }
            let save = format!("INSERT INTO {table} (who, n) VALUES (?, 1)");
            db.execute(&save, ["x"]).unwrap();
            assert!(db.execute(&save, [None::<String>]).is_err(), "{table}");
        }
        for (table, sql) in [
            ("d", "CREATE TABLE d (who BIGINT UNSIGNED PRIMARY KEY, n INT)"),
            ("e", "CREATE TABLE e (who INT(11) NOT NULL, n INT, PRIMARY KEY (`who`))"),
            ("f", "CREATE TABLE f (who INTEGER, n INT, CONSTRAINT k PRIMARY KEY (who))"),
        ] {
            for sql in translate(sql).unwrap() {
                db.execute(&sql, []).unwrap();
            }
            let save = format!("INSERT INTO {table} (who, n) VALUES (?, 1)");
            db.execute(&save, [7]).unwrap();
            assert!(db.execute(&save, [None::<i64>]).is_err(), "{table}");
            assert!(db.execute(&save, [7]).is_err(), "{table}");
            assert!(db.execute(&format!("INSERT INTO {table} (n) VALUES (2)"), []).is_err(), "{table}");
            let all = format!("SELECT group_concat(who) FROM {table}");
            assert_eq!(db.query_row(&all, [], |r| r.get::<_, String>(0)).unwrap(), "7");
        }
        // A counter still counts.
        for sql in translate("CREATE TABLE g (id INT AUTO_INCREMENT, n INT, PRIMARY KEY (id))").unwrap() {
            db.execute(&sql, []).unwrap();
        }
        db.execute("INSERT INTO g (id, n) VALUES (NULL, 1)", []).unwrap();
        assert_eq!(db.query_row("SELECT id FROM g", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }
}
