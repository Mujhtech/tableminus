//! The ER diagram's model: each table a card listing its columns, each
//! foreign key a link from its columns to the columns they reference, and
//! where the cards go.
//!
//! The layout is layered, as such diagrams are drawn by hand: a table sits
//! to the right of the tables it references, so links read left to right
//! from the referenced (one) side to the referencing (many) side. A layer
//! taller than the screen's proportions wraps into several columns, and
//! each table moves level with the tables it links to. Tables that are
//! linked together are kept together; tables with no links go in a grid of
//! their own. Sizes are in points at 100% zoom.
//!
//! A diagram is of one schema: keys to other schemas' tables are counted,
//! not drawn.

use std::collections::{BTreeMap, BTreeSet};

use tm_core::{ColumnInfo, ForeignKey, TableInfo};

/// The card's title bar.
pub const HEADER: f32 = 32.;
/// One column's row.
pub const ROW: f32 = 22.;
/// Below the last row.
pub const FOOTER: f32 = 6.;
/// Between layers, where the links run: this, and more for each link that
/// runs there, up to [`GAP_X_MAX`].
pub const GAP_X: f32 = 150.;
const GAP_X_MAX: f32 = 300.;
/// Between the columns of a layer that wraps.
const GAP_WRAP: f32 = 90.;
/// Between cards of a column.
pub const GAP_Y: f32 = 48.;
/// Between groups of linked tables.
const GAP_GROUP: f32 = 160.;
/// How much wider than tall a group is laid out, about as a screen is.
const ASPECT: f32 = 1.6;
/// About one character of the card's text.
const CHAR: f32 = 7.;

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub primary_key: bool,
    /// Part of a foreign key.
    pub foreign_key: bool,
    pub nullable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub info: TableInfo,
    pub columns: Vec<Column>,
    /// Points, at 100%.
    pub width: f32,
}

impl Table {
    /// Its name with its schema, to tell tables apart and to remember
    /// where each was put.
    pub fn key(&self) -> String {
        key(&self.info)
    }

    pub fn height(&self) -> f32 {
        HEADER + ROW * self.columns.len() as f32 + FOOTER
    }
}

/// A table and the columns its keys use.
fn key(info: &TableInfo) -> String {
    match &info.schema {
        Some(schema) => format!("{schema}.{}", info.name),
        None => info.name.clone(),
    }
}

/// A foreign key: `from_columns` of `from` reference `to_columns` of `to`.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub name: String,
    pub from: usize,
    pub from_columns: Vec<usize>,
    pub to: usize,
    pub to_columns: Vec<usize>,
    /// Its columns may be NULL: a row need not reference anything.
    pub optional: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diagram {
    pub tables: Vec<Table>,
    pub links: Vec<Link>,
    /// Foreign keys to tables not given, such as those of another schema.
    pub outside: usize,
}

impl Diagram {
    /// The tables with their columns and foreign keys, as the driver
    /// reports them. A foreign key to a table not among them is left out.
    pub fn new(tables: Vec<(TableInfo, Vec<ColumnInfo>, Vec<ForeignKey>)>) -> Self {
        let mut by_key = BTreeMap::new();
        let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (ix, (info, _, _)) in tables.iter().enumerate() {
            by_key.insert(key(info), ix);
            by_name.entry(info.name.as_str()).or_default().push(ix);
        }
        // The referenced table: by schema and name, else by name where it
        // is the only one (drivers without schemas leave it out), the
        // referencing table's own schema first.
        let find = |from: &TableInfo, to: &TableInfo| -> Option<usize> {
            if let Some(&ix) = by_key.get(&key(to)) {
                return Some(ix);
            }
            let same = by_name.get(to.name.as_str())?;
            match same.as_slice() {
                [only] => Some(*only),
                many => many.iter().copied().find(|&ix| tables[ix].0.schema == from.schema),
            }
        };
        let mut links = Vec::new();
        let mut outside = 0;
        for (from, (info, columns, keys)) in tables.iter().enumerate() {
            for fk in keys {
                let Some(to) = find(info, &fk.ref_table) else {
                    outside += 1;
                    continue;
                };
                let position = |columns: &[ColumnInfo], name: &str| columns.iter().position(|c| c.name == name);
                let from_columns: Vec<usize> = fk.columns.iter().filter_map(|c| position(columns, c)).collect();
                let to_columns: Vec<usize> = fk.ref_columns.iter().filter_map(|c| position(&tables[to].1, c)).collect();
                if from_columns.is_empty() {
                    continue;
                }
                let optional = from_columns.iter().all(|&c| columns[c].nullable);
                links.push(Link { name: fk.name.clone(), from, from_columns, to, to_columns, optional });
            }
        }
        let mut in_keys: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); tables.len()];
        for link in &links {
            in_keys[link.from].extend(link.from_columns.iter().copied());
        }
        let tables = tables
            .into_iter()
            .zip(in_keys)
            .map(|((info, columns, _), in_keys)| {
                let columns: Vec<Column> = columns
                    .into_iter()
                    .enumerate()
                    .map(|(ix, c)| Column {
                        foreign_key: in_keys.contains(&ix),
                        name: c.name,
                        data_type: c.data_type,
                        primary_key: c.primary_key,
                        nullable: c.nullable,
                    })
                    .collect();
                let width = width(&info.name, &columns);
                Table { info, columns, width }
            })
            .collect();
        Self { tables, links, outside }
    }

    /// The tables linked to `table`, either way.
    pub fn related(&self, table: usize) -> BTreeSet<usize> {
        self.links
            .iter()
            .filter_map(|l| match (l.from == table, l.to == table) {
                (true, _) => Some(l.to),
                (_, true) => Some(l.from),
                _ => None,
            })
            .collect()
    }

    /// Where each card goes, its top left corner.
    pub fn arrange(&self) -> Vec<(f32, f32)> {
        let n = self.tables.len();
        let mut parents: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
        let mut neighbours: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
        for link in self.links.iter().filter(|l| l.from != l.to) {
            parents[link.from].insert(link.to);
            neighbours[link.from].insert(link.to);
            neighbours[link.to].insert(link.from);
        }
        let mut blocks: Vec<Block> = Vec::new();
        let mut alone = Vec::new();
        let mut seen = vec![false; n];
        for start in 0..n {
            if seen[start] {
                continue;
            }
            let mut group = vec![start];
            seen[start] = true;
            let mut ix = 0;
            while ix < group.len() {
                for &next in &neighbours[group[ix]] {
                    if !seen[next] {
                        seen[next] = true;
                        group.push(next);
                    }
                }
                ix += 1;
            }
            if group.len() == 1 {
                alone.push(start);
            } else {
                group.sort_unstable();
                blocks.push(self.layered(&group, &parents, &neighbours));
            }
        }
        // The largest groups first; tables with no links last.
        blocks.sort_by(|a, b| (b.width * b.height).total_cmp(&(a.width * a.height)));
        if !alone.is_empty() {
            blocks.push(self.grid(&alone));
        }
        let mut positions = vec![(0., 0.); n];
        pack(&blocks, &mut positions);
        positions
    }

    /// A group of linked tables in layers, each table right of those it
    /// references.
    fn layered(&self, group: &[usize], parents: &[BTreeSet<usize>], neighbours: &[BTreeSet<usize>]) -> Block {
        let height = |t: usize| self.tables[t].height();
        let rank = ranks(group, parents);
        let layers_count = group.iter().map(|t| rank[t]).max().unwrap_or(0) + 1;
        let mut layers: Vec<Vec<usize>> = vec![Vec::new(); layers_count];
        for &table in group {
            layers[rank[&table]].push(table);
        }
        // Fewer crossings: each table near the middle of its neighbours in
        // the layers beside it, a few sweeps each way.
        let mut order: BTreeMap<usize, f32> = BTreeMap::new();
        let renumber = |layers: &[Vec<usize>], order: &mut BTreeMap<usize, f32>| {
            for layer in layers {
                for (ix, &t) in layer.iter().enumerate() {
                    order.insert(t, ix as f32);
                }
            }
        };
        renumber(&layers, &mut order);
        for sweep in 0..6 {
            let range: Vec<usize> = if sweep % 2 == 0 { (1..layers.len()).collect() } else { (0..layers.len().saturating_sub(1)).rev().collect() };
            for l in range {
                let beside = if sweep % 2 == 0 { l - 1 } else { l + 1 };
                let mut keyed: Vec<(f32, usize)> = layers[l]
                    .iter()
                    .map(|&t| {
                        let near: Vec<f32> =
                            neighbours[t].iter().filter(|n| rank.get(n) == Some(&beside)).map(|n| order[n]).collect();
                        let at = if near.is_empty() { order[&t] } else { near.iter().sum::<f32>() / near.len() as f32 };
                        (at, t)
                    })
                    .collect();
                keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                layers[l] = keyed.into_iter().map(|(_, t)| t).collect();
                renumber(&layers, &mut order);
            }
        }
        // A layer taller than the group's share of a screen wraps into
        // columns. Tables only referencing others go left, nearer what they
        // reference; those referenced from further right go right, nearer
        // what references them.
        let area: f32 = group.iter().map(|&t| (self.tables[t].width + GAP_X) * (height(t) + GAP_Y)).sum();
        let tallest_card = group.iter().map(|&t| height(t)).fold(0., f32::max);
        let cap = (area / ASPECT).sqrt().max(tallest_card);
        let referenced_later =
            |t: usize, l: usize| neighbours[t].iter().any(|n| rank.get(n).is_some_and(|&r| r > l) && parents[*n].contains(&t));
        let mut columns: Vec<(usize, Vec<usize>)> = Vec::new();
        for (l, layer) in layers.iter().enumerate() {
            let total = stack_height(layer.iter().map(|&t| height(t)));
            let wraps = ((total / cap).round() as usize).clamp(1, layer.len().max(1));
            if wraps == 1 {
                columns.push((l, layer.clone()));
                continue;
            }
            let (left, right): (Vec<usize>, Vec<usize>) = layer.iter().partition(|&&t| !referenced_later(t, l));
            let share = total / wraps as f32;
            let mut column = Vec::new();
            let mut filled = 0.;
            let mut made = 0;
            for t in left.into_iter().chain(right) {
                if !column.is_empty() && filled + height(t) / 2. > share && made + 1 < wraps {
                    columns.push((l, std::mem::take(&mut column)));
                    made += 1;
                    filled = 0.;
                }
                filled += height(t) + GAP_Y;
                column.push(t);
            }
            columns.push((l, column));
        }
        // Across: each layer's columns, then a gutter as wide as the links
        // through it need.
        let mut xs = Vec::with_capacity(columns.len());
        let (mut x, mut gap) = (0., 0.);
        for (ix, (l, column)) in columns.iter().enumerate() {
            xs.push(x);
            x += column.iter().map(|&t| self.tables[t].width).fold(0., f32::max);
            gap = match columns.get(ix + 1) {
                Some((next, _)) if next == l => GAP_WRAP,
                _ => {
                    let through = self.links.iter().filter(|k| k.from != k.to).filter(|k| match (rank.get(&k.to), rank.get(&k.from)) {
                        (Some(&to), Some(&from)) => to <= *l && *l < from,
                        _ => false,
                    });
                    (GAP_X + 4. * through.count() as f32).min(GAP_X_MAX)
                }
            };
            x += gap;
        }
        // Down: each column centred, then each table level with the middle
        // of the tables it links to, as far as its column lets it.
        let block_height = columns.iter().map(|(_, c)| stack_height(c.iter().map(|&t| height(t)))).fold(0., f32::max);
        let mut ys: BTreeMap<usize, f32> = BTreeMap::new();
        for (_, column) in &columns {
            let mut y = (block_height - stack_height(column.iter().map(|&t| height(t)))) / 2.;
            for &t in column {
                ys.insert(t, y);
                y += height(t) + GAP_Y;
            }
        }
        for sweep in 0..8 {
            let order: Vec<usize> = if sweep % 2 == 0 { (0..columns.len()).collect() } else { (0..columns.len()).rev().collect() };
            for c in order {
                let column = &mut columns[c].1;
                let wanted = |t: usize, ys: &BTreeMap<usize, f32>| {
                    let near: Vec<f32> =
                        neighbours[t].iter().filter(|&&n| n != t).map(|&n| ys[&n] + height(n) / 2.).collect();
                    if near.is_empty() { ys[&t] + height(t) / 2. } else { near.iter().sum::<f32>() / near.len() as f32 }
                };
                let mut keyed: Vec<(f32, usize)> = column.iter().map(|&t| (wanted(t, &ys), t)).collect();
                keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                *column = keyed.iter().map(|&(_, t)| t).collect();
                let heights: Vec<f32> = column.iter().map(|&t| height(t)).collect();
                let tops: Vec<f32> = keyed.iter().zip(&heights).map(|(&(at, _), h)| at - h / 2.).collect();
                for (&t, y) in column.iter().zip(place(&tops, &heights, block_height)) {
                    ys.insert(t, y);
                }
            }
        }
        let cards = columns
            .iter()
            .zip(&xs)
            .flat_map(|((_, column), &x)| column.iter().map(move |&t| (t, x)))
            .map(|(t, x)| (t, x, ys[&t]))
            .collect();
        Block { cards, width: x - gap, height: block_height }
    }

    /// Tables with no links, in rows.
    fn grid(&self, tables: &[usize]) -> Block {
        let per_row = ((tables.len() as f32 * 1.5).sqrt().ceil() as usize).clamp(1, 8);
        let mut cards = Vec::new();
        let (mut y, mut width) = (0., 0f32);
        for row in tables.chunks(per_row) {
            let mut x = 0.;
            let mut tallest = 0f32;
            for &t in row {
                cards.push((t, x, y));
                x += self.tables[t].width + GAP_Y;
                tallest = tallest.max(self.tables[t].height());
            }
            width = width.max(x - GAP_Y);
            y += tallest + GAP_Y;
        }
        Block { cards, width, height: y - GAP_Y }
    }

    /// Where a link leaves its table and where it arrives, each with the
    /// side it faces (-1 left, 1 right), given the cards' positions.
    pub fn route(&self, link: &Link, positions: &[(f32, f32)]) -> ((f32, f32, f32), (f32, f32, f32)) {
        let (from, to) = (&self.tables[link.from], &self.tables[link.to]);
        let ((fx, fy), (tx, ty)) = (positions[link.from], positions[link.to]);
        let row_y = |y: f32, columns: &[usize]| y + HEADER + ROW * (columns.first().copied().unwrap_or(0) as f32 + 0.5);
        let (from_y, to_y) = (row_y(fy, &link.from_columns), row_y(ty, &link.to_columns));
        let (from_side, to_side) = if link.from == link.to {
            (1., 1.)
        } else if fx + from.width + 24. <= tx {
            (1., -1.)
        } else if tx + to.width + 24. <= fx {
            (-1., 1.)
        } else {
            // One above the other: both on the right, a loop out and back.
            (1., 1.)
        };
        let edge = |x: f32, width: f32, side: f32| if side > 0. { x + width } else { x };
        (
            (edge(fx, from.width, from_side), from_y, from_side),
            (edge(tx, to.width, to_side), to_y, to_side),
        )
    }
}

/// The smallest box around every card.
pub fn bounds(diagram: &Diagram, positions: &[(f32, f32)]) -> Option<(f32, f32, f32, f32)> {
    diagram.tables.iter().zip(positions).fold(None, |acc, (table, &(x, y))| {
        let (x2, y2) = (x + table.width, y + table.height());
        Some(match acc {
            None => (x, y, x2, y2),
            Some((a, b, c, d)) => (a.min(x), b.min(y), c.max(x2), d.max(y2)),
        })
    })
}

/// Most pixels a PNG of the diagram gets: a few hundred tables at twice
/// the size would take gigabytes.
const MAX_PIXELS: f32 = 60_000_000.;

/// `svg` (a diagram drawn as SVG) as a PNG, at twice its size or as near
/// as [`MAX_PIXELS`] allows, its text in the system's fonts.
pub fn png(svg: &str) -> Result<Vec<u8>, String> {
    use resvg::{tiny_skia, usvg};
    let mut options = usvg::Options::default();
    options.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_str(svg, &options).map_err(|e| e.to_string())?;
    let size = tree.size();
    let scale = (MAX_PIXELS / (size.width() * size.height())).sqrt().min(2.);
    let (width, height) = ((size.width() * scale).ceil() as u32, (size.height() * scale).ceil() as u32);
    let mut pixmap = tiny_skia::Pixmap::new(width.max(1), height.max(1)).ok_or("The diagram is too large to draw")?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    pixmap.encode_png().map_err(|e| e.to_string())
}

/// Wide enough for the longest name and type, within reason.
fn width(name: &str, columns: &[Column]) -> f32 {
    let longest = columns
        .iter()
        .map(|c| c.name.chars().count() + c.data_type.chars().count().min(24) + 3)
        .max()
        .unwrap_or(0)
        .max(name.chars().count() + 4);
    (44. + CHAR * longest as f32).clamp(170., 380.)
}

/// Each table's layer: one past the furthest of the tables it references,
/// so referenced tables come first. A cycle is cut where it closes.
fn ranks(group: &[usize], parents: &[BTreeSet<usize>]) -> BTreeMap<usize, usize> {
    let members: BTreeSet<usize> = group.iter().copied().collect();
    let mut rank: BTreeMap<usize, usize> = BTreeMap::new();
    let mut on_path = BTreeSet::new();
    fn visit(
        t: usize,
        parents: &[BTreeSet<usize>],
        members: &BTreeSet<usize>,
        rank: &mut BTreeMap<usize, usize>,
        on_path: &mut BTreeSet<usize>,
    ) -> usize {
        if let Some(&r) = rank.get(&t) {
            return r;
        }
        on_path.insert(t);
        let mut r = 0;
        for &p in &parents[t] {
            if members.contains(&p) && !on_path.contains(&p) {
                r = r.max(visit(p, parents, members, rank, on_path) + 1);
            }
        }
        on_path.remove(&t);
        rank.insert(t, r);
        r
    }
    for &t in group {
        visit(t, parents, &members, &mut rank, &mut on_path);
    }
    // A table that references nothing, such as a list of currencies, sits
    // just left of the nearest table referencing it, not at the far left.
    for &t in group {
        if parents[t].iter().any(|p| members.contains(p)) {
            continue;
        }
        let nearest = group.iter().filter(|&&c| c != t && parents[c].contains(&t)).map(|c| rank[c]).min();
        if let Some(nearest) = nearest {
            rank.insert(t, nearest.saturating_sub(1));
        }
    }
    rank
}

/// A column of cards of these heights, with gaps between.
fn stack_height(heights: impl Iterator<Item = f32>) -> f32 {
    let (sum, count) = heights.fold((0., 0), |(sum, count), h| (sum + h, count + 1));
    sum + GAP_Y * (count as f32 - 1.).max(0.)
}

/// Tops for a column of cards, in order and apart, each as near its wanted
/// top as the others let it (least squares), all within `0..bottom`.
fn place(wanted: &[f32], heights: &[f32], bottom: f32) -> Vec<f32> {
    // Less what the cards above take, a top must not decrease down the
    // column: pool neighbours that would, at their mean.
    let mut offsets = Vec::with_capacity(heights.len());
    let mut above = 0.;
    for h in heights {
        offsets.push(above);
        above += h + GAP_Y;
    }
    let mut pools: Vec<(f32, usize)> = Vec::new();
    for (w, o) in wanted.iter().zip(&offsets) {
        pools.push((w - o, 1));
        while let [.., (a, n), (b, m)] = pools[..] {
            if a / n as f32 <= b / m as f32 {
                break;
            }
            pools.truncate(pools.len() - 2);
            pools.push((a + b, n + m));
        }
    }
    let room = (bottom - stack_height(heights.iter().copied())).max(0.);
    pools
        .iter()
        .flat_map(|&(sum, n)| std::iter::repeat_n((sum / n as f32).clamp(0., room), n))
        .zip(&offsets)
        .map(|(z, o)| z + o)
        .collect()
}

/// Cards placed within a box of their own, from its top left.
struct Block {
    cards: Vec<(usize, f32, f32)>,
    width: f32,
    height: f32,
}

/// Blocks in rows, wrapping at a width that keeps the whole about as wide
/// as a screen is to its height.
fn pack(blocks: &[Block], positions: &mut [(f32, f32)]) {
    let area: f32 = blocks.iter().map(|b| (b.width + GAP_GROUP) * (b.height + GAP_GROUP)).sum();
    let widest = blocks.iter().map(|b| b.width).fold(0., f32::max);
    let limit = (area * 1.6).sqrt().max(widest);
    let (mut x, mut y, mut row_height) = (0., 0., 0f32);
    for block in blocks {
        if x > 0. && x + block.width > limit {
            x = 0.;
            y += row_height + GAP_GROUP;
            row_height = 0.;
        }
        for &(t, cx, cy) in &block.cards {
            positions[t] = (x + cx, y + cy);
        }
        x += block.width + GAP_GROUP;
        row_height = row_height.max(block.height);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn svg_becomes_a_png_twice_its_size() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20" viewBox="0 0 40 20">
            <rect width="40" height="20" fill="#336699"/><text x="4" y="14" font-size="12">users</text></svg>"##;
        let png = super::png(svg).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        // Width and height, from the IHDR chunk.
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 80);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 40);
    }

    use tm_core::TableKind;

    use super::*;

    fn table(name: &str) -> TableInfo {
        TableInfo { schema: None, name: name.into(), kind: TableKind::Table }
    }

    fn column(name: &str, primary_key: bool, nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: "integer".into(),
            nullable,
            default: None,
            primary_key,
            comment: None,
            ..Default::default()
        }
    }

    fn fk(columns: &[&str], to: &str, ref_columns: &[&str]) -> ForeignKey {
        ForeignKey {
            name: format!("fk_{to}"),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            ref_table: table(to),
            ref_columns: ref_columns.iter().map(|c| c.to_string()).collect(),
            on_update: None,
            on_delete: None,
            ..Default::default()
        }
    }

    /// customers ← orders ← order_items → products; categories ← products;
    /// employees → employees (a manager); and two tables with no links.
    fn shop() -> Diagram {
        Diagram::new(vec![
            (table("order_items"), vec![column("id", true, false), column("order_id", false, false), column("product_id", false, false)], vec![fk(&["order_id"], "orders", &["id"]), fk(&["product_id"], "products", &["id"])]),
            (table("customers"), vec![column("id", true, false), column("email", false, false)], vec![]),
            (table("orders"), vec![column("id", true, false), column("customer_id", false, true)], vec![fk(&["customer_id"], "customers", &["id"])]),
            (table("products"), vec![column("id", true, false), column("category_id", false, true)], vec![fk(&["category_id"], "categories", &["id"]), fk(&["x"], "gone", &["id"])]),
            (table("categories"), vec![column("id", true, false)], vec![]),
            (table("employees"), vec![column("id", true, false), column("manager_id", false, true)], vec![fk(&["manager_id"], "employees", &["id"])]),
            (table("settings"), vec![column("key", true, false)], vec![]),
            (table("logs"), vec![column("id", true, false)], vec![]),
        ])
    }

    fn overlaps(d: &Diagram, p: &[(f32, f32)], a: usize, b: usize) -> bool {
        let (ta, tb) = (&d.tables[a], &d.tables[b]);
        p[a].0 < p[b].0 + tb.width && p[b].0 < p[a].0 + ta.width && p[a].1 < p[b].1 + tb.height() && p[b].1 < p[a].1 + ta.height()
    }

    #[test]
    fn links_resolve_their_tables_and_columns() {
        let d = shop();
        // The key to a missing table is left out, and counted.
        assert_eq!(d.links.len(), 5);
        assert_eq!(d.outside, 1);
        let items = &d.links[0];
        assert_eq!((items.from, items.from_columns.as_slice(), items.to, items.to_columns.as_slice()), (0, &[1][..], 2, &[0][..]));
        assert!(!items.optional);
        assert!(d.links[2].optional, "orders.customer_id may be NULL");
        assert!(d.tables[0].columns[1].foreign_key && !d.tables[0].columns[0].foreign_key);
        assert_eq!(d.related(2), BTreeSet::from([0, 1]));
        assert_eq!(d.related(5), BTreeSet::from([5]));
    }

    #[test]
    fn referenced_tables_sit_left_and_nothing_overlaps() {
        let d = shop();
        let p = d.arrange();
        for link in d.links.iter().filter(|l| l.from != l.to) {
            assert!(p[link.to].0 + d.tables[link.to].width < p[link.from].0, "{} left of {}", d.tables[link.to].info.name, d.tables[link.from].info.name);
        }
        for a in 0..d.tables.len() {
            for b in a + 1..d.tables.len() {
                assert!(!overlaps(&d, &p, a, b), "{} and {}", d.tables[a].info.name, d.tables[b].info.name);
            }
        }
        // The same every time.
        assert_eq!(p, d.arrange());
    }

    #[test]
    fn cycles_and_schemas() {
        // a → b → c → a, and a table in another schema with the same name.
        let mut other = table("a");
        other.schema = Some("archive".into());
        let d = Diagram::new(vec![
            (table("a"), vec![column("id", true, false), column("b_id", false, false)], vec![fk(&["b_id"], "b", &["id"])]),
            (table("b"), vec![column("id", true, false), column("c_id", false, false)], vec![fk(&["c_id"], "c", &["id"])]),
            (table("c"), vec![column("id", true, false), column("a_id", false, false)], vec![fk(&["a_id"], "a", &["id"])]),
            (other, vec![column("id", true, false)], vec![]),
        ]);
        assert_eq!(d.links[2].to, 0, "the table with no schema, as named");
        let p = d.arrange();
        assert_eq!(p.len(), 4);
        for a in 0..4 {
            for b in a + 1..4 {
                assert!(!overlaps(&d, &p, a, b));
            }
        }
    }

    #[test]
    fn a_tall_layer_wraps_into_columns() {
        // One table that fifty reference, as `users` often is: one column
        // would be fifty cards tall.
        let mut tables = vec![(table("hub"), vec![column("id", true, false)], vec![])];
        for ix in 0..50 {
            let mut columns = vec![column("id", true, false), column("hub_id", false, false)];
            columns.extend((0..8).map(|c| column(&format!("c{c}"), false, true)));
            tables.push((table(&format!("t{ix:02}")), columns, vec![fk(&["hub_id"], "hub", &["id"])]));
        }
        let d = Diagram::new(tables);
        let p = d.arrange();
        let (x1, y1, x2, y2) = bounds(&d, &p).unwrap();
        assert!(x2 - x1 > (y2 - y1), "wider than tall: {}×{}", x2 - x1, y2 - y1);
        let columns: BTreeSet<i32> = (1..=50).map(|t| p[t].0 as i32).collect();
        assert!(columns.len() >= 4, "{} columns", columns.len());
        for t in 1..=50 {
            assert!(p[0].0 + d.tables[0].width < p[t].0);
        }
        for a in 0..d.tables.len() {
            for b in a + 1..d.tables.len() {
                assert!(!overlaps(&d, &p, a, b), "{} and {}", d.tables[a].info.name, d.tables[b].info.name);
            }
        }
        // The hub is level with the middle of what references it.
        let middle = |t: usize| p[t].1 + d.tables[t].height() / 2.;
        assert!((middle(0) - (y1 + y2) / 2.).abs() < (y2 - y1) / 4.);
    }

    #[test]
    fn lookup_tables_sit_beside_their_users() {
        // a ← b ← c, and currencies referenced only by c.
        let d = Diagram::new(vec![
            (table("a"), vec![column("id", true, false)], vec![]),
            (table("b"), vec![column("id", true, false), column("a_id", false, false)], vec![fk(&["a_id"], "a", &["id"])]),
            (
                table("c"),
                vec![column("id", true, false), column("b_id", false, false), column("currency_id", false, false)],
                vec![fk(&["b_id"], "b", &["id"]), fk(&["currency_id"], "currencies", &["id"])],
            ),
            (table("currencies"), vec![column("id", true, false)], vec![]),
        ]);
        let p = d.arrange();
        assert!(p[3].0 > p[0].0 + d.tables[0].width, "currencies right of a");
        assert!(p[3].0 + d.tables[3].width < p[2].0, "and left of c");
    }

    #[test]
    fn cards_go_near_where_wanted_in_order() {
        let tops = place(&[100., 90., 500.], &[50., 50., 50.], 1000.);
        // The first two would collide: they share the difference.
        assert_eq!(tops, [46., 144., 500.]);
        assert_eq!(place(&[-100.], &[50.], 1000.), [0.]);
        assert_eq!(place(&[2000.], &[50.], 1000.), [950.]);
        // A column with no room stays where it is.
        assert_eq!(place(&[300., 300.], &[100., 100.], 248.), [0., 148.]);
    }

    #[test]
    fn links_leave_from_the_facing_sides() {
        let d = shop();
        let mut p = vec![(0., 0.); d.tables.len()];
        p[2] = (0., 0.); // orders
        p[0] = (400., 100.); // order_items, to its right
        let ((fx, fy, fs), (tx, ty, ts)) = d.route(&d.links[0], &p);
        assert_eq!((fx, fs), (400., -1.));
        assert_eq!((tx, ts), (d.tables[2].width, 1.));
        assert_eq!(fy, 100. + HEADER + ROW * 1.5, "order_items.order_id");
        assert_eq!(ty, HEADER + ROW * 0.5, "orders.id");
        // A table referencing itself loops on its right.
        let self_link = d.links.iter().find(|l| l.from == l.to).unwrap();
        let ((_, _, fs), (_, _, ts)) = d.route(self_link, &p);
        assert_eq!((fs, ts), (1., 1.));
        assert!(bounds(&d, &d.arrange()).is_some());
    }
}
