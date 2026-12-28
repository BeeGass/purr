//! Reading the measurements: tables with tabs between the cells and names in the first line.

use std::path::PathBuf;

/// What is wrong with the measurements, for whoever ran the program.
#[derive(Debug)]
pub(crate) struct Problem(pub(crate) String);

/// The directory with the measurements.
pub(crate) struct Results {
    dir: PathBuf,
}

pub(crate) struct Table {
    file: String,
    names: Vec<String>,
    rows: Vec<Vec<String>>,
}

#[derive(Clone, Copy)]
pub(crate) struct Row<'a> {
    table: &'a Table,
    cells: &'a [String],
}

impl Results {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub(crate) fn table(&self, file: &str) -> Result<Table, Problem> {
        let path = self.dir.join(file);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| Problem(format!("{}: {e}", path.display())))?;
        let cells = |line: &str| line.split('\t').map(str::to_owned).collect::<Vec<_>>();
        let mut lines = text.lines();
        let names = lines.next().map_or_else(Vec::new, cells);
        Ok(Table {
            file: file.to_owned(),
            names,
            rows: lines.map(cells).collect(),
        })
    }
}

impl Table {
    pub(crate) fn rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows.iter().map(|cells| Row { table: self, cells })
    }

    /// The rows whose cells have these values.
    pub(crate) fn matching<'a>(
        &'a self,
        wanted: &'a [(&str, &str)],
    ) -> impl Iterator<Item = Row<'a>> {
        self.rows()
            .filter(move |row| wanted.iter().all(|(name, value)| row.text(name) == *value))
    }

    /// The mean of a column over the rounds of a measurement.
    pub(crate) fn mean(&self, wanted: &[(&str, &str)], column: &str) -> Result<f64, Problem> {
        let values = self
            .matching(wanted)
            .map(|row| row.number(column))
            .collect::<Result<Vec<_>, _>>()?;
        if values.is_empty() {
            return Err(Problem(format!("{} has nothing for {wanted:?}", self.file)));
        }
        Ok(values.iter().sum::<f64>() / values.len() as f64)
    }
}

impl<'a> Row<'a> {
    pub(crate) fn text(self, name: &str) -> &'a str {
        let at = self.table.names.iter().position(|n| n == name);
        at.and_then(|at| self.cells.get(at))
            .map_or("", String::as_str)
    }

    pub(crate) fn number(self, name: &str) -> Result<f64, Problem> {
        let text = self.text(name);
        text.parse()
            .map_err(|_| Problem(format!("{}: {name} is '{text}'", self.table.file)))
    }
}
