//! Command line client, for scripts and tests.

use dataarc_engine::engine::Engine;
use dataarc_engine::session::{Outcome, Session, StatementResult, STACK};
use dataarc_engine::types::{Value, DataType};
use dataarc_engine::util::Error;
use std::io::{BufRead, Write};
use std::path::PathBuf;

const HELP: &str = "\
DataArc command line

  dataarc-cli [options]              read SQL from standard input
  dataarc-cli [options] -c \"SQL\"     run SQL and exit
  dataarc-cli [options] -f FILE      run a script and exit

  --data DIR   data directory (default: DATAARC_DATA or DataArc in the user folder)
  --db NAME    database to use
  --pipe       for programs: batches end with a line \\g, rows come tab separated,
               and every batch ends with a line #OK or #ERR message

At the prompt, end a statement with a semicolon. \\q quits.";

struct Args {
    data: PathBuf,
    db: Option<String>,
    run: Option<String>,
    pipe: bool,
}

fn args() -> Result<Args, String> {
    let home = || PathBuf::from(std::env::var_os("USERPROFILE").or(std::env::var_os("HOME")).unwrap_or(".".into()));
    let data = std::env::var_os("DATAARC_DATA").map_or_else(|| home().join("DataArc"), PathBuf::from);
    let mut a = Args { data, db: None, run: None, pipe: false };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or(format!("{k} needs a value"));
        match &k[..] {
            "--data" => a.data = val()?.into(),
            "--db" => a.db = Some(val()?),
            "-c" => a.run = Some(val()?),
            "-f" => {
                let f = val()?;
                a.run = Some(std::fs::read_to_string(&f).map_err(|e| format!("{f}: {e}"))?.trim_start_matches('\u{feff}').to_string());
            }
            "--pipe" => a.pipe = true,
            _ => return Err(HELP.into()),
        }
    }
    Ok(a)
}

fn main() {
    let a = match args() {
        Ok(a) => a,
        Err(m) => {
            eprintln!("{m}");
            std::process::exit(2);
        }
    };
    let t = std::thread::Builder::new().stack_size(STACK).spawn(move || run(a)).unwrap();
    std::process::exit(if t.join().unwrap_or(false) { 0 } else { 1 });
}

fn complain(e: &Error, sql: &str) {
    let at = e.pos.map_or(String::new(), |p| {
        let before = &sql.as_bytes()[..p.min(sql.len())];
        format!("line {}: ", before.iter().filter(|b| **b == b'\n').count() + 1)
    });
    eprintln!("error: {at}{e}");
}

fn run(a: Args) -> bool {
    let engine = match Engine::open(&a.data) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: {e}");
            return false;
        }
    };
    let mut s = Session::new(engine.clone());
    if let Some(d) = &a.db {
        if let Err(e) = s.use_database(d) {
            eprintln!("error: {e}");
            return false;
        }
    }
    let ok = if let Some(sql) = &a.run {
        s.execute(sql, &mut print).map_err(|e| complain(&e, sql)).is_ok()
    } else if a.pipe {
        pipe(&mut s);
        true
    } else {
        repl(&mut s);
        true
    };
    drop(s);
    engine.close();
    ok
}

fn repl(s: &mut Session) {
    let mut buf = String::new();
    loop {
        print!("{}", if buf.is_empty() { "dataarc> " } else { "      -> " });
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if !matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) || line.trim() == "\\q" {
            return;
        }
        buf.push_str(&line);
        if buf.trim_end().ends_with(';') {
            let _ = s.execute(&buf, &mut print).map_err(|e| complain(&e, &buf));
            buf.clear();
        } else if buf.trim().is_empty() {
            buf.clear();
        }
    }
}

fn pipe(s: &mut Session) {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut sql = String::new();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if line != "\\g" {
            sql.push_str(&line);
            sql.push('\n');
            continue;
        }
        let r = s.execute(&sql, &mut |r| match r.outcome {
            Outcome::Rows(q) => {
                for b in &q.batches {
                    for i in 0..b.len {
                        for (c, (col, (_, ty))) in b.cols.iter().zip(&q.columns).enumerate() {
                            let v = col.get(i);
                            let t = match v {
                                Value::Null => "\\N".into(),
                                _ => v.display(*ty).replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t"),
                            };
                            let _ = write!(out, "{}{t}", if c > 0 { "\t" } else { "" });
                        }
                        let _ = writeln!(out);
                    }
                }
            }
            Outcome::Changed(what, n) => drop(writeln!(out, "#{what} {n}")),
            Outcome::Done(_) => {}
        });
        let _ = match r {
            Ok(()) => writeln!(out, "#OK"),
            Err(e) => writeln!(out, "#ERR {:?}: {}", e.kind, e.msg.replace('\n', " ")),
        };
        let _ = out.flush();
        sql.clear();
    }
}

fn print(r: StatementResult) {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let ms = r.elapsed.as_secs_f64() * 1000.0;
    let _ = match r.outcome {
        Outcome::Done(m) => writeln!(out, "{m} ({ms:.1} ms)"),
        Outcome::Changed(what, n) => writeln!(out, "{n} row{} {what} ({ms:.1} ms)", if n == 1 { "" } else { "s" }),
        Outcome::Rows(q) => (|| {
            // Column widths come from the first rows only, so long results start quickly.
            let mut width: Vec<usize> = q.columns.iter().map(|c| c.0.chars().count()).collect();
            let rows = || q.batches.iter().flat_map(|b| (0..b.len).map(move |i| (b, i)));
            let text = |v: Value, ty: DataType| v.display(ty).replace(['\n', '\r', '\t'], " ");
            for (b, i) in rows().take(1000) {
                for (c, w) in width.iter_mut().enumerate() {
                    *w = (*w).max(text(b.cols[c].get(i), q.columns[c].1).chars().count()).min(60);
                }
            }
            let right = |ty: DataType| ty.is_int() || ty == DataType::Float;
            for (c, w) in q.columns.iter().zip(&width) {
                if right(c.1) { write!(out, " {:>w$} ", c.0, w = *w)? } else { write!(out, " {:<w$} ", c.0, w = *w)? }
            }
            writeln!(out)?;
            for w in &width {
                write!(out, " {} ", "-".repeat(*w))?;
            }
            writeln!(out)?;
            for (b, i) in rows() {
                for (c, w) in width.iter().enumerate() {
                    let ty = q.columns[c].1;
                    let t = text(b.cols[c].get(i), ty);
                    if right(ty) { write!(out, " {t:>w$} ", w = *w)? } else { write!(out, " {t:<w$} ", w = *w)? }
                }
                writeln!(out)?;
            }
            writeln!(out, "({} row{}, {ms:.1} ms)\n", q.rows, if q.rows == 1 { "" } else { "s" })
        })(),
    };
}
