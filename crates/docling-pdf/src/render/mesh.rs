//! Mesh shadings (ISO 32000-1, 8.7.4.5.5–8.7.4.5.8): free-form and lattice
//! triangle meshes (types 4 and 5), Coons and tensor-product patches (types 6
//! and 7), their colours interpolated across each triangle.
//!
//! The patches follow docling-parse 7.29's `render_tensor_mesh`: every patch
//! is a 16 × 16 grid of triangle pairs on its Bézier surface, a pixel takes
//! the colour of the triangle its centre lies in, and the whole mesh goes to
//! one opaque layer that is composited once — so an edge two triangles share
//! does not blend with the page twice. docling-parse 7.29 draws type 7 this
//! way, type 6 as a fill pattern only and without a `/Function`, and types 4
//! and 5 not at all; the one rasterizer here serves all four.

use lopdf::{Dictionary, Document};
use tiny_skia::{Pixmap, PremultipliedColorU8};

use super::color::ColorSpace;
use super::function::Function;
use super::geom::{Box2, Mat};
use super::objects::{get, get_int, nums};

/// How finely a patch is cut along each side.
const STEPS: usize = 16;
/// The triangles and patches one shading may hold; the rest is not drawn.
const MAX_TRIANGLES: usize = 200_000;
const MAX_PATCHES: usize = 50_000;
/// The pixel tests one shading may cost, in areas of the layer it is drawn
/// into: a file can stack tens of thousands of page-sized patches, a real
/// mesh covers its area a few times over.
const MAX_OVERDRAW: u64 = 256;
/// The samples a `/Function` is tabulated into over the mesh's parameter.
const RAMP: usize = 1024;

/// A point with its colour: RGB in `0..=255`, or — under a `/Function` — the
/// parameter in the first component, in ramp steps.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Vertex {
    p: (f64, f64),
    c: [f64; 3],
}

/// A patch as 16 control points in stream order (type 7's: the boundary
/// counter-clockwise, then the four inner ones) and its corner colours.
#[derive(Debug, Clone)]
struct Patch {
    points: [(f64, f64); 16],
    colors: [[f64; 3]; 4],
}

/// The control point `p(i, j)` of the surface in stream order, by `[j][i]`:
/// `j` runs along the first edge in the stream (v), `i` across it (u).
const CONTROL: [[usize; 4]; 4] = [[0, 11, 10, 9], [1, 12, 15, 8], [2, 13, 14, 7], [3, 4, 5, 6]];

/// A decoded mesh, its points in device space.
pub struct Mesh {
    triangles: Vec<[Vertex; 3]>,
    patches: Vec<Patch>,
    /// The colours of the `/Function` over the parameter, when there is one.
    ramp: Option<Vec<[f64; 3]>>,
}

impl Mesh {
    /// Read the stream `data` of a shading dictionary of type `stype`, its
    /// points taken through `matrix` to device space. `None` for a shading
    /// whose dictionary is unusable or that holds nothing to draw; a stream
    /// that ends mid-record keeps what came before.
    pub fn read(
        doc: &Document,
        stype: i64,
        d: &Dictionary,
        data: &[u8],
        cs: &ColorSpace,
        func: Option<&Function>,
        matrix: Mat,
    ) -> Option<Mesh> {
        let bits = |key: &[u8], default: i64, min: i64, max: i64| {
            get_int(doc, d, key).unwrap_or(default).clamp(min, max) as u32
        };
        let decode = get(doc, d, b"Decode").and_then(|o| nums(doc, o))?;
        let ncomp = if func.is_some() { 1 } else { cs.components() };
        if decode.len() < 4 + 2 * ncomp || decode.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let mut reader = Reader {
            bits: BitReader::new(data),
            coord_bits: bits(b"BitsPerCoordinate", 16, 1, 32),
            comp_bits: bits(b"BitsPerComponent", 16, 1, 16),
            flag_bits: bits(b"BitsPerFlag", 8, 2, 8),
            decode: &decode,
            cs: func.is_none().then_some(cs),
            matrix,
        };
        let mut mesh = Mesh {
            triangles: Vec::new(),
            patches: Vec::new(),
            ramp: func.map(|f| {
                (0..RAMP)
                    .map(|i| {
                        let t = i as f64 / (RAMP - 1) as f64;
                        rgb255(cs, &f.eval(&[decode[4] + t * (decode[5] - decode[4])]))
                    })
                    .collect()
            }),
        };
        match stype {
            4 => mesh.read_free_form(&mut reader),
            5 => {
                let per_row = get_int(doc, d, b"VerticesPerRow").unwrap_or(2).max(2) as usize;
                mesh.read_lattice(&mut reader, per_row);
            }
            6 | 7 => mesh.read_patches(&mut reader, stype == 6),
            _ => {}
        }
        (!mesh.triangles.is_empty() || !mesh.patches.is_empty()).then_some(mesh)
    }

    /// Type 4: a vertex with flag 0 starts a triangle, 1 and 2 extend the
    /// previous one over its second or third side.
    fn read_free_form(&mut self, r: &mut Reader) {
        let mut prev: Option<[Vertex; 3]> = None;
        while self.triangles.len() < MAX_TRIANGLES {
            let Some((flag, v)) = r.flagged_vertex() else {
                return;
            };
            let next = match (flag, prev) {
                (1, Some([_, b, c])) => [b, c, v],
                (2, Some([a, _, c])) => [a, c, v],
                (0, _) => {
                    let (Some((_, b)), Some((_, c))) = (r.flagged_vertex(), r.flagged_vertex())
                    else {
                        return;
                    };
                    [v, b, c]
                }
                _ => return,
            };
            self.triangles.push(next);
            prev = Some(next);
        }
    }

    /// Type 5: rows of `per_row` vertices, a cell of four making two
    /// triangles.
    fn read_lattice(&mut self, r: &mut Reader, per_row: usize) {
        let mut above: Vec<Vertex> = Vec::new();
        while self.triangles.len() < MAX_TRIANGLES {
            let mut row = Vec::new();
            for _ in 0..per_row {
                let Some(v) = r.vertex() else { return };
                row.push(v);
            }
            for (a, b) in above.windows(2).zip(row.windows(2)) {
                self.triangles.push([a[0], a[1], b[0]]);
                self.triangles.push([a[1], b[1], b[0]]);
            }
            above = row;
        }
    }

    /// Types 6 and 7: a patch of its own (flag 0), or one that takes an edge
    /// and its two colours from the patch before (Table 85). The records are
    /// packed — only the end of the stream is padded.
    fn read_patches(&mut self, r: &mut Reader, coons: bool) {
        let n = if coons { 12 } else { 16 };
        while self.patches.len() < MAX_PATCHES {
            let Some(flag) = r.flag() else { return };
            let mut patch = Patch {
                points: [(0.0, 0.0); 16],
                colors: [[0.0; 3]; 4],
            };
            let (first_point, first_color) = if flag == 0 {
                (0, 0)
            } else {
                let Some(prev) = self.patches.last() else {
                    return;
                };
                for i in 0..4 {
                    patch.points[i] = prev.points[(3 * flag + i) % 12];
                }
                patch.colors[0] = prev.colors[flag];
                patch.colors[1] = prev.colors[(flag + 1) % 4];
                (4, 2)
            };
            for p in &mut patch.points[first_point..n] {
                let Some(v) = r.point() else { return };
                *p = v;
            }
            for c in &mut patch.colors[first_color..] {
                let Some(v) = r.color() else { return };
                *c = v;
            }
            if coons {
                patch.fill_inner_points();
            }
            self.patches.push(patch);
        }
    }

    /// Draw the mesh into a layer of its own, bounded by `area` (the part of
    /// the canvas that is painted): the layer's corner on the canvas and its pixels, opaque where
    /// the mesh is. `None` when nothing of it lies inside.
    pub fn rasterize(&self, area: Box2) -> Option<(i32, i32, Pixmap)> {
        let mut b = Bounds::EMPTY;
        for v in self.triangles.iter().flatten() {
            b.add(v.p);
        }
        // A Bézier surface lies in the hull of its control points.
        for p in self.patches.iter().flat_map(|p| &p.points) {
            b.add(*p);
        }
        let (x0, y0) = (b.x0.max(area.x0).floor(), b.y0.max(area.y0).floor());
        let (x1, y1) = (b.x1.min(area.x1).ceil(), b.y1.min(area.y1).ceil());
        if !(x0 < x1 && y0 < y1) {
            return None;
        }
        // A pixel of margin: the layer is sampled with its edge repeated, and
        // past the mesh that has to be nothing.
        let (x0, y0, x1, y1) = (x0 - 1.0, y0 - 1.0, x1 + 1.0, y1 + 1.0);
        let mut layer = Pixmap::new((x1 - x0) as u32, (y1 - y0) as u32)?;
        let mut raster = Raster {
            width: layer.width() as usize,
            height: layer.height() as usize,
            budget: u64::from(layer.width()) * u64::from(layer.height()) * MAX_OVERDRAW,
            px: layer.pixels_mut(),
            ramp: self.ramp.as_deref(),
        };
        let shift = |v: &Vertex| Vertex {
            p: (v.p.0 - x0, v.p.1 - y0),
            c: v.c,
        };
        for t in &self.triangles {
            raster.triangle([shift(&t[0]), shift(&t[1]), shift(&t[2])]);
        }
        for p in &self.patches {
            raster.patch(p, (x0, y0));
        }
        if raster.budget == 0 {
            docling_core::debug_log!(
                "docling-pdf render: a mesh shading covers its area more than {MAX_OVERDRAW} times — the rest is not drawn"
            );
        }
        Some((x0 as i32, y0 as i32, layer))
    }
}

impl Patch {
    /// A Coons patch as the tensor-product patch it is (8.7.4.5.8): the four
    /// inner control points that give the same surface.
    fn fill_inner_points(&mut self) {
        let p = self.points;
        let inner = |near: usize, sides: [usize; 2], ends: [usize; 2], over: [usize; 2], far| {
            let f = |g: fn(&(f64, f64)) -> f64| {
                let v = |i: usize| g(&p[i]);
                (-4.0 * v(near) + 6.0 * (v(sides[0]) + v(sides[1]))
                    - 2.0 * (v(ends[0]) + v(ends[1]))
                    + 3.0 * (v(over[0]) + v(over[1]))
                    - v(far))
                    / 9.0
            };
            (f(|q| q.0), f(|q| q.1))
        };
        // In stream order p00 p01 p02 p03 p13 p23 p33 p32 p31 p30 p20 p10.
        self.points[12] = inner(0, [1, 11], [3, 9], [8, 4], 6); // p11
        self.points[13] = inner(3, [2, 4], [0, 6], [7, 11], 9); // p12
        self.points[14] = inner(6, [7, 5], [9, 3], [2, 10], 0); // p22
        self.points[15] = inner(9, [8, 10], [6, 0], [1, 5], 3); // p21
    }
}

/// The values of a mesh stream, decoded and mapped.
struct Reader<'a> {
    bits: BitReader<'a>,
    coord_bits: u32,
    comp_bits: u32,
    flag_bits: u32,
    decode: &'a [f64],
    /// `None` under a `/Function`, where the one component is its parameter.
    cs: Option<&'a ColorSpace>,
    matrix: Mat,
}

impl Reader<'_> {
    /// The edge flag: its low two bits, whatever width it is stored in.
    fn flag(&mut self) -> Option<usize> {
        Some((self.bits.read(self.flag_bits)? & 3) as usize)
    }

    /// The next sample as a fraction of its full scale.
    fn fraction(&mut self, bits: u32) -> Option<f64> {
        let max = ((1u64 << bits) - 1) as f64;
        Some(f64::from(self.bits.read(bits)?) / max)
    }

    fn ranged(&mut self, bits: u32, at: usize) -> Option<f64> {
        let t = self.fraction(bits)?;
        Some((1.0 - t) * self.decode[at] + t * self.decode[at + 1])
    }

    fn point(&mut self) -> Option<(f64, f64)> {
        let x = self.ranged(self.coord_bits, 0)?;
        let y = self.ranged(self.coord_bits, 2)?;
        Some(self.matrix.apply(x, y))
    }

    fn color(&mut self) -> Option<[f64; 3]> {
        let Some(cs) = self.cs else {
            let t = self.fraction(self.comp_bits)?;
            return Some([t * (RAMP - 1) as f64, 0.0, 0.0]);
        };
        let comps = (0..cs.components())
            .map(|c| self.ranged(self.comp_bits, 4 + 2 * c))
            .collect::<Option<Vec<f64>>>()?;
        Some(rgb255(cs, &comps))
    }

    /// A vertex of a triangle mesh, padded to a whole number of bytes.
    fn vertex(&mut self) -> Option<Vertex> {
        let v = Vertex {
            p: self.point()?,
            c: self.color()?,
        };
        self.bits.align();
        Some(v)
    }

    fn flagged_vertex(&mut self) -> Option<(usize, Vertex)> {
        Some((self.flag()?, self.vertex()?))
    }
}

fn rgb255(cs: &ColorSpace, comps: &[f64]) -> [f64; 3] {
    cs.to_rgb(comps)
        .unwrap_or([0.0; 3])
        .map(|v| v.clamp(0.0, 1.0) * 255.0)
}

/// The layer being drawn.
struct Raster<'a> {
    width: usize,
    height: usize,
    px: &'a mut [PremultipliedColorU8],
    /// Pixel tests left ([`MAX_OVERDRAW`]).
    budget: u64,
    ramp: Option<&'a [[f64; 3]]>,
}

impl Raster<'_> {
    /// Every pixel whose centre lies in the triangle takes its colour there.
    fn triangle(&mut self, [a, b, c]: [Vertex; 3]) {
        let (ux, uy) = (b.p.0 - a.p.0, b.p.1 - a.p.1);
        let (vx, vy) = (c.p.0 - a.p.0, c.p.1 - a.p.1);
        let det = ux * vy - uy * vx;
        if !det.is_finite() || det.abs() < 1e-12 {
            return;
        }
        let mut t = Bounds::EMPTY;
        for v in [&a, &b, &c] {
            t.add(v.p);
        }
        // The casts saturate: what is left of 0 starts at 0.
        let (x0, x1) = (
            t.x0.floor() as usize,
            (t.x1.ceil() as usize).min(self.width),
        );
        let (y0, y1) = (
            t.y0.floor() as usize,
            (t.y1.ceil() as usize).min(self.height),
        );
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cost = ((x1 - x0) * (y1 - y0)) as u64;
        if cost > self.budget {
            self.budget = 0;
            return;
        }
        self.budget -= cost;
        // A centre on a shared edge belongs to both triangles, not to neither.
        const EDGE: f64 = -1e-8;
        for y in y0..y1 {
            let dy = y as f64 + 0.5 - a.p.1;
            for x in x0..x1 {
                let dx = x as f64 + 0.5 - a.p.0;
                let wb = (dx * vy - dy * vx) / det;
                let wc = (ux * dy - uy * dx) / det;
                let wa = 1.0 - wb - wc;
                if wa < EDGE || wb < EDGE || wc < EDGE {
                    continue;
                }
                let mix = |k: usize| wa * a.c[k] + wb * b.c[k] + wc * c.c[k];
                let rgb = match self.ramp {
                    Some(ramp) => ramp[(mix(0).max(0.0).round() as usize).min(ramp.len() - 1)],
                    None => [mix(0), mix(1), mix(2)],
                };
                let [r, g, b] = rgb.map(|v| v.round() as u8);
                if let Some(c) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                    self.px[y * self.width + x] = c;
                }
            }
        }
    }

    /// The patch's surface as a grid of triangle pairs, drawn in the order
    /// of growing `v`, then `u`: where a patch folds over itself, the later
    /// part lies on top.
    fn patch(&mut self, patch: &Patch, origin: (f64, f64)) {
        let mut b = Bounds::EMPTY;
        for p in &patch.points {
            b.add((p.0 - origin.0, p.1 - origin.1));
        }
        let (w, h) = (self.width as f64, self.height as f64);
        // (Written so that a NaN coordinate skips the patch too.)
        if self.budget == 0 || !(b.x1 > 0.0 && b.y1 > 0.0 && b.x0 < w && b.y0 < h) {
            return;
        }
        // A patch smaller than the grid is cut no finer than its pixels.
        let steps = ((b.x1 - b.x0).max(b.y1 - b.y0).ceil() as usize).clamp(1, STEPS);
        let basis = |k: usize| {
            let t = k as f64 / steps as f64;
            let r = 1.0 - t;
            [r * r * r, 3.0 * r * r * t, 3.0 * r * t * t, t * t * t]
        };
        let grid: Vec<Vec<Vertex>> = (0..=steps)
            .map(|row| {
                let (v, bv) = (row as f64 / steps as f64, basis(row));
                (0..=steps)
                    .map(|col| {
                        let (u, bu) = (col as f64 / steps as f64, basis(col));
                        let (mut x, mut y) = (-origin.0, -origin.1);
                        for (ctrl, wv) in CONTROL.iter().zip(bv) {
                            for (&i, wu) in ctrl.iter().zip(bu) {
                                x += wv * wu * patch.points[i].0;
                                y += wv * wu * patch.points[i].1;
                            }
                        }
                        let q = &patch.colors;
                        Vertex {
                            p: (x, y),
                            c: std::array::from_fn(|k| {
                                (1.0 - v) * ((1.0 - u) * q[0][k] + u * q[3][k])
                                    + v * ((1.0 - u) * q[1][k] + u * q[2][k])
                            }),
                        }
                    })
                    .collect()
            })
            .collect();
        for rows in grid.windows(2) {
            for (lo, hi) in rows[0].windows(2).zip(rows[1].windows(2)) {
                self.triangle([lo[0], lo[1], hi[1]]);
                self.triangle([lo[0], hi[1], hi[0]]);
            }
        }
    }
}

/// A growing bounding box.
struct Bounds {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Bounds {
    const EMPTY: Bounds = Bounds {
        x0: f64::INFINITY,
        y0: f64::INFINITY,
        x1: f64::NEG_INFINITY,
        y1: f64::NEG_INFINITY,
    };

    fn add(&mut self, (x, y): (f64, f64)) {
        self.x0 = self.x0.min(x);
        self.y0 = self.y0.min(y);
        self.x1 = self.x1.max(x);
        self.y1 = self.y1.max(y);
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> BitReader<'a> {
        BitReader { data, pos: 0 }
    }

    fn read(&mut self, bits: u32) -> Option<u32> {
        if self.pos + bits as usize > self.data.len() * 8 {
            return None;
        }
        let mut v: u64 = 0;
        for _ in 0..bits {
            let byte = self.data[self.pos / 8];
            let bit = (byte >> (7 - self.pos % 8)) & 1;
            v = (v << 1) | u64::from(bit);
            self.pos += 1;
        }
        Some(v as u32)
    }

    fn align(&mut self) {
        self.pos = self.pos.div_ceil(8) * 8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    fn patch(points: [(f64, f64); 12]) -> Patch {
        let mut p = Patch {
            points: [(0.0, 0.0); 16],
            colors: [[255.0, 0.0, 0.0]; 4],
        };
        p.points[..12].copy_from_slice(&points);
        p.fill_inner_points();
        p
    }

    /// The tensor form of a Coons patch is the same surface: the tensor
    /// product against the Coons formula (8.7.4.5.7) on a patch no side of
    /// which is straight.
    #[test]
    fn a_coons_patch_is_its_tensor_form() {
        let p = patch([
            (0.0, 0.0),
            (-9.0, 11.0),
            (7.0, 19.0),
            (2.0, 31.0),
            (12.0, 40.0),
            (19.0, 22.0),
            (33.0, 30.0),
            (41.0, 18.0),
            (25.0, 9.0),
            (30.0, -3.0),
            (21.0, 6.0),
            (8.0, -7.0),
        ])
        .points;
        let bez = |t: f64| {
            let r = 1.0 - t;
            [r * r * r, 3.0 * r * r * t, 3.0 * r * t * t, t * t * t]
        };
        let side = |ids: [usize; 4], t: f64| {
            let b = bez(t);
            (0..4).fold((0.0, 0.0), |a, k| {
                (a.0 + b[k] * p[ids[k]].0, a.1 + b[k] * p[ids[k]].1)
            })
        };
        for (u, v) in [(0.5, 0.5), (0.2, 0.7), (0.9, 0.1), (0.0, 0.4), (1.0, 0.6)] {
            let (d1, d2) = (side([0, 1, 2, 3], v), side([9, 8, 7, 6], v));
            let (c1, c2) = (side([0, 11, 10, 9], u), side([3, 4, 5, 6], u));
            let coons = |f: fn((f64, f64)) -> f64| {
                (1.0 - v) * f(c1) + v * f(c2) + (1.0 - u) * f(d1) + u * f(d2)
                    - (1.0 - v) * ((1.0 - u) * f(p[0]) + u * f(p[9]))
                    - v * ((1.0 - u) * f(p[3]) + u * f(p[6]))
            };
            let (bu, bv) = (bez(u), bez(v));
            let (mut x, mut y) = (0.0, 0.0);
            for j in 0..4 {
                for i in 0..4 {
                    x += bv[j] * bu[i] * p[CONTROL[j][i]].0;
                    y += bv[j] * bu[i] * p[CONTROL[j][i]].1;
                }
            }
            assert!((x - coons(|q| q.0)).abs() < 1e-9, "x at {u},{v}");
            assert!((y - coons(|q| q.1)).abs() < 1e-9, "y at {u},{v}");
        }
    }

    /// Page-sized patches by the thousand cost a bounded number of pixel
    /// tests, and coordinates far off the page none.
    #[test]
    fn the_work_of_a_mesh_is_bounded() {
        let big = |s: f64| {
            patch([
                (0.0, 0.0),
                (0.0, s),
                (0.0, 2.0 * s),
                (0.0, 3.0 * s),
                (s, 3.0 * s),
                (2.0 * s, 3.0 * s),
                (3.0 * s, 3.0 * s),
                (3.0 * s, 2.0 * s),
                (3.0 * s, s),
                (3.0 * s, 0.0),
                (2.0 * s, 0.0),
                (s, 0.0),
            ])
        };
        let area = Box2::new(0.0, 0.0, 60.0, 60.0);
        let mesh = Mesh {
            triangles: Vec::new(),
            patches: vec![big(20.0); MAX_PATCHES],
            ramp: None,
        };
        let (x, y, layer) = mesh.rasterize(area).expect("drawn");
        assert_eq!((x, y, layer.width(), layer.height()), (-1, -1, 62, 62));
        assert_eq!(layer.pixel(30, 30).unwrap().red(), 255);
        assert_eq!(layer.pixel(0, 30).unwrap().alpha(), 0, "the margin");
        for s in [1e300, f64::MAX, f64::NAN] {
            let mesh = Mesh {
                triangles: Vec::new(),
                patches: vec![big(s)],
                ramp: None,
            };
            mesh.rasterize(area);
        }
    }

    /// A stream cut anywhere, or of noise, reads without a panic.
    #[test]
    fn a_broken_stream_keeps_what_came_before() {
        let doc = Document::with_version("1.5");
        let cs = ColorSpace::DeviceGray;
        let noise: Vec<u8> = (0..400u32).map(|i| (i * 7919 % 251) as u8).collect();
        for stype in 4..=7 {
            for flag_bits in [2, 8] {
                let d = dictionary! {
                    "BitsPerCoordinate" => 16, "BitsPerComponent" => 8,
                    "BitsPerFlag" => flag_bits, "VerticesPerRow" => 3,
                    "Decode" => vec![
                        0.into(), 90.into(), 0.into(), 90.into(), 0.into(), 1.into(),
                    ],
                };
                for n in (0..noise.len()).step_by(7) {
                    if let Some(m) =
                        Mesh::read(&doc, stype, &d, &noise[..n], &cs, None, Mat::IDENTITY)
                    {
                        m.rasterize(Box2::new(0.0, 0.0, 90.0, 90.0));
                    }
                }
            }
        }
    }
}
