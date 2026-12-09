//! A `sql::Driver` op the runtime calls back into from a test's goroutine
//! keeps the goroutine's own stack budget, so an op that re-enters the VM a
//! few hundred times finishes instead of reporting a stack overflow.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("file has a parent")).unwrap();
    std::fs::write(path, text).unwrap();
}

const DRIVER: &str = r#"use std::{database::sql, errors}

struct Conn {}
struct Stmt { sql: String }
struct Rows { left: i64 }

struct Deep {}

fn deep(n: i64) -> i64 {
    if n == 0 { return 0 }
    #[n].map(|v| deep(v - 1) + 1)[0]
}

impl sql::Driver for Deep {
    type Conn = Conn
    type Stmt = Stmt
    type Rows = Rows

    fn open(&self, url: String) -> Result<Conn, errors::Error> { Ok(Conn {}) }
    fn prepare(&self, conn: &mut Conn, sql: String) -> Result<Stmt, errors::Error> { Ok(Stmt { sql }) }
    fn execute(&self, stmt: &mut Stmt, params: Vec<sql::Value>) -> Result<sql::ExecResult, errors::Error> {
        Ok(sql::ExecResult { rows_affected: deep(stmt.sql.to_i64().unwrap_or(0)) })
    }
    fn query(&self, stmt: &mut Stmt, params: Vec<sql::Value>) -> Result<Rows, errors::Error> { Ok(Rows { left: 0 }) }
    fn columns(&self, rows: Rows) -> Vec<String> { #[] }
    fn next_row(&self, rows: &mut Rows) -> Result<Option<Vec<sql::Value>>, errors::Error> { Ok(None) }
}

pub fn affected(depth: i64) -> Result<i64, errors::Error> {
    sql::register_native("deep", Deep {})
    let mut db = sql::open("deep", "deep://")?
    let done = db.execute(f"{depth}", [])?
    db.close()?
    Ok(done)
}

#[cfg(test)]
mod tests {
    use std::errors

    #[test]
    fn a_deep_driver_op_finishes() -> Result<(), errors::Error> {
        assert_eq(super::affected(400)?, 400)
        Ok(())
    }
}
"#;

#[test]
fn a_driver_op_in_a_test_keeps_the_goroutine_stack_budget() {
    let root = std::env::temp_dir().join(format!("gos-driver-stack-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        &root.join("project.toml"),
        "[project]\nid = \"example.com/deepdriver\"\nversion = \"0.1.0\"\n",
    );
    write(&root.join("src/driver.gos"), DRIVER);
    write(
        &root.join("src/main.gos"),
        "use driver\n\nfn main() {\n    println(f\"{driver::affected(10).unwrap_or(-1)}\")\n}\n",
    );
    let out = Command::new(gos_bin())
        .arg("test")
        .current_dir(&root)
        .output()
        .expect("run gos test");
    let _ = std::fs::remove_dir_all(&root);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed, 0 failed"),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
}
