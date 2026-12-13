//! Plain left-aligned tables for human output.

pub struct Table {
    head: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(head: &[&str]) -> Table {
        Table { head: head.iter().map(|s| s.to_uppercase()).collect(), rows: Vec::new() }
    }
    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn render(&self) -> String {
        let n = self.head.len();
        let mut w: Vec<usize> = self.head.iter().map(|h| h.chars().count()).collect();
        for r in &self.rows {
            for (i, c) in r.iter().enumerate().take(n) {
                w[i] = w[i].max(c.chars().count().min(60));
            }
        }
        let mut out = String::new();
        let line = |cells: &[String], out: &mut String| {
            let mut parts = Vec::new();
            for (i, c) in cells.iter().enumerate().take(n) {
                let c: String = if i + 1 < n && c.chars().count() > 60 { c.chars().take(59).chain(['…']).collect() } else { c.clone() };
                if i + 1 == n {
                    parts.push(c);
                } else {
                    let pad = w[i].saturating_sub(c.chars().count());
                    parts.push(format!("{c}{}", " ".repeat(pad)));
                }
            }
            out.push_str(parts.join("  ").trim_end());
            out.push('\n');
        };
        line(&self.head, &mut out);
        for r in &self.rows {
            line(r, &mut out);
        }
        out
    }
    pub fn print(&self) {
        print!("{}", self.render());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn renders_aligned() {
        let mut t = super::Table::new(&["id", "state"]);
        t.row(vec!["asr".into(), "running".into()]);
        t.row(vec!["kaorou-daemon".into(), "-".into()]);
        assert_eq!(t.render(), "ID             STATE\nasr            running\nkaorou-daemon  -\n");
    }
}
