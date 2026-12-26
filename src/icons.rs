//! Hand-drawn vector icon set for the egui frontend.
//!
//! Every icon is painted from simple geometry on a 24×24 grid, so it stays
//! crisp at any DPI, follows the active light/dark palette, and needs no
//! external image/font dependency.

use eframe::egui::{self, Color32, FontId, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, Vec2};

/// Names of all icons available in the set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    Logo,
    Terminal,
    Server,
    Globe,
    Monitor,
    Folder,
    FolderPlus,
    File,
    Cloud,
    Plus,
    Close,
    Search,
    History,
    Settings,
    Layout,
    Grid,
    Layers,
    Sidebar,
    Tools,
    Keyboard,
    Mic,
    Volume,
    Sparkles,
    Bot,
    Shield,
    Check,
    CheckCircle,
    XCircle,
    Warning,
    Info,
    Refresh,
    SplitVertical,
    SplitHorizontal,
    Maximize,
    Edit,
    Trash,
    Star,
    StarFilled,
    Play,
    Stop,
    Pause,
    Download,
    Upload,
    Save,
    Copy,
    Lock,
    Key,
    Activity,
    Link,
    Cpu,
    Memory,
    Disk,
    GitBranch,
    Command,
    Bell,
    ChevronDown,
    ChevronRight,
    ArrowRight,
    Send,
    Clock,
    External,
}

const VIEW: f32 = 24.0;

struct Pen<'a> {
    painter: &'a egui::Painter,
    rect: Rect,
    scale: f32,
    stroke: Stroke,
    color: Color32,
}

impl<'a> Pen<'a> {
    fn new(painter: &'a egui::Painter, rect: Rect, color: Color32) -> Self {
        let side = rect.width().min(rect.height());
        let sq = Rect::from_center_size(rect.center(), Vec2::splat(side));
        let scale = side / VIEW;
        let px = (side * 0.078).clamp(1.15, 2.1);
        Self {
            painter,
            rect: sq,
            scale,
            stroke: Stroke::new(px, color),
            color,
        }
    }

    fn pt(&self, x: f32, y: f32) -> Pos2 {
        Pos2::new(
            self.rect.left() + x * self.scale,
            self.rect.top() + y * self.scale,
        )
    }

    fn poly(&self, pts: &[(f32, f32)], closed: bool) {
        let v: Vec<Pos2> = pts.iter().map(|&(x, y)| self.pt(x, y)).collect();
        if v.len() < 2 {
            return;
        }
        if closed {
            self.painter.add(Shape::closed_line(v, self.stroke));
        } else {
            self.painter.add(Shape::line(v, self.stroke));
        }
    }

    fn seg(&self, a: (f32, f32), b: (f32, f32)) {
        self.painter
            .line_segment([self.pt(a.0, a.1), self.pt(b.0, b.1)], self.stroke);
    }

    fn circle(&self, cx: f32, cy: f32, r: f32) {
        self.painter
            .circle_stroke(self.pt(cx, cy), r * self.scale, self.stroke);
    }

    fn dot(&self, cx: f32, cy: f32, r: f32) {
        self.painter
            .circle_filled(self.pt(cx, cy), r * self.scale, self.color);
    }

    fn rrect(&self, x1: f32, y1: f32, x2: f32, y2: f32, r: f32) {
        let rect = Rect::from_min_max(self.pt(x1, y1), self.pt(x2, y2));
        self.painter.rect_stroke(rect, r * self.scale, self.stroke);
    }

    fn fill_rrect(&self, x1: f32, y1: f32, x2: f32, y2: f32, r: f32) {
        let rect = Rect::from_min_max(self.pt(x1, y1), self.pt(x2, y2));
        self.painter.rect_filled(rect, r * self.scale, self.color);
    }

    fn filled_poly(&self, pts: &[(f32, f32)]) {
        let v: Vec<Pos2> = pts.iter().map(|&(x, y)| self.pt(x, y)).collect();
        self.painter
            .add(Shape::convex_polygon(v, self.color, Stroke::NONE));
    }

    /// Sample an elliptical arc from `start` to `end` (degrees, clockwise in
    /// screen coordinates) and draw it as a polyline.
    fn arc(&self, cx: f32, cy: f32, rx: f32, ry: f32, start: f32, end: f32) {
        let steps = 18;
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let a = (start + (end - start) * t).to_radians();
            pts.push((cx + rx * a.cos(), cy + ry * a.sin()));
        }
        self.poly(&pts, false);
    }

    fn star(&self, cx: f32, cy: f32, outer: f32, inner: f32, filled: bool) {
        let mut pts = Vec::with_capacity(10);
        for i in 0..10 {
            let angle = (-90.0 + i as f32 * 36.0).to_radians();
            let r = if i % 2 == 0 { outer } else { inner };
            pts.push((cx + r * angle.cos(), cy + r * angle.sin()));
        }
        if filled {
            // A thick closed outline gives a clean filled star without
            // needing concave polygon triangulation.
            let v: Vec<Pos2> = pts.iter().map(|&(x, y)| self.pt(x, y)).collect();
            let thick = Stroke::new((self.scale * 2.4).max(1.6), self.color);
            self.painter.add(Shape::closed_line(v, thick));
        } else {
            self.poly(&pts, true);
        }
    }

    fn draw(&self, icon: Icon) {
        match icon {
            Icon::Logo => {
                // Filled rounded tile is painted by `logo`; here draw prompt.
                self.poly(&[(7.0, 8.5), (11.5, 12.0), (7.0, 15.5)], false);
                self.seg((13.5, 15.5), (18.0, 15.5));
            }
            Icon::Terminal => {
                self.rrect(2.8, 4.2, 21.2, 19.8, 2.6);
                self.poly(&[(7.2, 9.0), (10.6, 12.0), (7.2, 15.0)], false);
                self.seg((13.0, 15.0), (17.2, 15.0));
            }
            Icon::Server => {
                self.rrect(3.0, 4.0, 21.0, 10.4, 2.0);
                self.rrect(3.0, 13.6, 21.0, 20.0, 2.0);
                self.dot(7.0, 7.2, 1.15);
                self.dot(7.0, 16.8, 1.15);
                self.seg((11.0, 7.2), (17.0, 7.2));
                self.seg((11.0, 16.8), (17.0, 16.8));
            }
            Icon::Globe => {
                self.circle(12.0, 12.0, 9.0);
                self.seg((3.2, 12.0), (20.8, 12.0));
                self.arc(12.0, 12.0, 4.4, 9.0, -90.0, 90.0);
                self.arc(12.0, 12.0, 4.4, 9.0, 90.0, 270.0);
                self.seg((5.0, 7.6), (19.0, 7.6));
                self.seg((5.0, 16.4), (19.0, 16.4));
            }
            Icon::Monitor => {
                self.rrect(2.8, 4.0, 21.2, 16.8, 2.2);
                self.seg((12.0, 16.8), (12.0, 20.6));
                self.seg((8.0, 20.6), (16.0, 20.6));
            }
            Icon::Folder => {
                self.poly(
                    &[
                        (3.0, 6.6),
                        (9.6, 6.6),
                        (11.6, 9.0),
                        (21.0, 9.0),
                        (21.0, 19.4),
                        (3.0, 19.4),
                    ],
                    true,
                );
            }
            Icon::FolderPlus => {
                self.poly(
                    &[
                        (3.0, 6.6),
                        (9.6, 6.6),
                        (11.6, 9.0),
                        (21.0, 9.0),
                        (21.0, 19.4),
                        (3.0, 19.4),
                    ],
                    true,
                );
                self.seg((12.0, 11.8), (12.0, 16.6));
                self.seg((9.6, 14.2), (14.4, 14.2));
            }
            Icon::File => {
                self.poly(
                    &[
                        (6.0, 3.0),
                        (14.0, 3.0),
                        (20.0, 9.0),
                        (20.0, 21.0),
                        (6.0, 21.0),
                    ],
                    true,
                );
                self.poly(&[(14.0, 3.0), (14.0, 9.0), (20.0, 9.0)], false);
                self.seg((9.0, 14.0), (17.0, 14.0));
                self.seg((9.0, 17.5), (15.0, 17.5));
            }
            Icon::Cloud => {
                self.poly(
                    &[
                        (6.8, 18.2),
                        (4.8, 16.2),
                        (4.8, 13.0),
                        (6.6, 11.0),
                        (9.2, 10.6),
                        (10.8, 7.4),
                        (14.2, 6.2),
                        (17.6, 7.6),
                        (19.2, 10.4),
                        (21.0, 11.6),
                        (21.2, 14.2),
                        (19.8, 16.6),
                        (17.6, 18.2),
                    ],
                    true,
                );
            }
            Icon::Plus => {
                self.seg((12.0, 4.5), (12.0, 19.5));
                self.seg((4.5, 12.0), (19.5, 12.0));
            }
            Icon::Close => {
                self.seg((5.5, 5.5), (18.5, 18.5));
                self.seg((18.5, 5.5), (5.5, 18.5));
            }
            Icon::Search => {
                self.circle(10.4, 10.4, 6.4);
                self.seg((15.3, 15.3), (20.8, 20.8));
            }
            Icon::History => {
                self.arc(12.0, 12.0, 8.4, 8.4, 30.0, 325.0);
                self.poly(&[(3.2, 8.0), (3.8, 12.2), (7.8, 10.6)], false);
                self.poly(&[(12.0, 7.2), (12.0, 12.2), (15.8, 14.4)], false);
            }
            Icon::Settings => {
                self.seg((3.5, 6.0), (20.5, 6.0));
                self.seg((3.5, 12.0), (20.5, 12.0));
                self.seg((3.5, 18.0), (20.5, 18.0));
                self.circle(9.0, 6.0, 2.2);
                self.circle(15.5, 12.0, 2.2);
                self.circle(7.5, 18.0, 2.2);
            }
            Icon::Layout => {
                self.rrect(3.0, 4.0, 21.0, 20.0, 2.4);
                self.seg((9.4, 4.0), (9.4, 20.0));
                self.seg((9.4, 12.0), (21.0, 12.0));
            }
            Icon::Grid => {
                self.rrect(3.2, 3.2, 10.4, 10.4, 1.8);
                self.rrect(13.6, 3.2, 20.8, 10.4, 1.8);
                self.rrect(3.2, 13.6, 10.4, 20.8, 1.8);
                self.rrect(13.6, 13.6, 20.8, 20.8, 1.8);
            }
            Icon::Layers => {
                self.poly(&[(12.0, 3.2), (21.0, 8.2), (12.0, 13.2), (3.0, 8.2)], true);
                self.poly(&[(3.0, 12.2), (12.0, 17.2), (21.0, 12.2)], false);
                self.poly(&[(3.0, 16.2), (12.0, 21.2), (21.0, 16.2)], false);
            }
            Icon::Sidebar => {
                self.rrect(3.0, 4.0, 21.0, 20.0, 2.4);
                self.seg((9.2, 4.0), (9.2, 20.0));
                self.poly(&[(15.4, 9.2), (12.8, 12.0), (15.4, 14.8)], false);
            }
            Icon::Tools => {
                // Wrench: diagonal handle + open jaw.
                self.arc(17.2, 6.8, 4.0, 4.0, -40.0, 220.0);
                self.poly(
                    &[
                        (14.4, 9.0),
                        (19.2, 4.2),
                        (21.0, 6.0),
                        (16.2, 10.8),
                        (13.6, 12.2),
                        (4.0, 21.0),
                        (3.0, 20.0),
                        (11.8, 10.4),
                    ],
                    true,
                );
            }
            Icon::Keyboard => {
                self.rrect(2.8, 5.8, 21.2, 18.2, 2.2);
                for x in [6.6_f32, 10.0, 13.4, 16.8] {
                    self.dot(x, 9.8, 0.8);
                }
                for x in [6.6_f32, 10.0, 13.4, 16.8] {
                    self.dot(x, 13.0, 0.8);
                }
                self.seg((8.0, 16.0), (16.0, 16.0));
            }
            Icon::Mic => {
                self.rrect(9.0, 3.0, 15.0, 13.4, 3.0);
                self.poly(
                    &[
                        (5.8, 11.4),
                        (5.8, 12.6),
                        (7.4, 15.6),
                        (10.0, 17.0),
                        (14.0, 17.0),
                        (16.6, 15.6),
                        (18.2, 12.6),
                        (18.2, 11.4),
                    ],
                    false,
                );
                self.seg((12.0, 17.0), (12.0, 21.0));
                self.seg((8.4, 21.0), (15.6, 21.0));
            }
            Icon::Volume => {
                self.poly(
                    &[
                        (3.6, 9.2),
                        (7.6, 9.2),
                        (12.6, 5.2),
                        (12.6, 18.8),
                        (7.6, 14.8),
                        (3.6, 14.8),
                    ],
                    true,
                );
                self.arc(12.4, 12.0, 5.4, 5.6, -52.0, 52.0);
                self.arc(12.4, 12.0, 9.0, 8.6, -48.0, 48.0);
            }
            Icon::Sparkles => {
                self.poly(
                    &[
                        (10.4, 3.6),
                        (12.1, 8.7),
                        (17.2, 10.4),
                        (12.1, 12.1),
                        (10.4, 17.2),
                        (8.7, 12.1),
                        (3.6, 10.4),
                        (8.7, 8.7),
                    ],
                    true,
                );
                self.poly(
                    &[
                        (18.6, 13.8),
                        (19.5, 16.3),
                        (22.0, 17.2),
                        (19.5, 18.1),
                        (18.6, 20.6),
                        (17.7, 18.1),
                        (15.2, 17.2),
                        (17.7, 16.3),
                    ],
                    true,
                );
            }
            Icon::Bot => {
                self.rrect(4.0, 7.8, 20.0, 19.2, 3.0);
                self.seg((12.0, 3.6), (12.0, 7.8));
                self.dot(12.0, 3.2, 1.1);
                self.dot(9.0, 12.8, 1.25);
                self.dot(15.0, 12.8, 1.25);
                self.seg((9.0, 16.4), (15.0, 16.4));
                self.seg((4.0, 12.0), (2.2, 12.0));
                self.seg((20.0, 12.0), (21.8, 12.0));
            }
            Icon::Shield => {
                self.poly(
                    &[
                        (12.0, 2.8),
                        (20.0, 6.0),
                        (20.0, 12.0),
                        (18.0, 17.0),
                        (12.0, 21.2),
                        (6.0, 17.0),
                        (4.0, 12.0),
                        (4.0, 6.0),
                    ],
                    true,
                );
                self.poly(&[(8.4, 12.0), (11.0, 14.6), (15.8, 9.4)], false);
            }
            Icon::Check => {
                self.poly(&[(4.5, 12.5), (9.5, 17.5), (19.5, 6.5)], false);
            }
            Icon::CheckCircle => {
                self.circle(12.0, 12.0, 9.0);
                self.poly(&[(7.6, 12.2), (10.8, 15.4), (16.6, 8.8)], false);
            }
            Icon::XCircle => {
                self.circle(12.0, 12.0, 9.0);
                self.seg((8.4, 8.4), (15.6, 15.6));
                self.seg((15.6, 8.4), (8.4, 15.6));
            }
            Icon::Warning => {
                self.poly(&[(12.0, 3.2), (21.4, 20.0), (2.6, 20.0)], true);
                self.seg((12.0, 9.0), (12.0, 14.2));
                self.dot(12.0, 17.2, 1.05);
            }
            Icon::Info => {
                self.circle(12.0, 12.0, 9.0);
                self.dot(12.0, 7.6, 1.1);
                self.seg((12.0, 11.0), (12.0, 17.0));
            }
            Icon::Refresh => {
                self.arc(12.0, 12.0, 8.4, 8.4, -55.0, 235.0);
                self.poly(&[(4.4, 7.2), (5.0, 11.8), (9.4, 10.6)], false);
            }
            Icon::SplitVertical => {
                self.rrect(3.0, 4.0, 21.0, 20.0, 2.4);
                self.seg((12.0, 4.0), (12.0, 20.0));
            }
            Icon::SplitHorizontal => {
                self.rrect(3.0, 4.0, 21.0, 20.0, 2.4);
                self.seg((3.0, 12.0), (21.0, 12.0));
            }
            Icon::Maximize => {
                self.poly(&[(4.0, 9.0), (4.0, 4.0), (9.0, 4.0)], false);
                self.poly(&[(15.0, 4.0), (20.0, 4.0), (20.0, 9.0)], false);
                self.poly(&[(20.0, 15.0), (20.0, 20.0), (15.0, 20.0)], false);
                self.poly(&[(9.0, 20.0), (4.0, 20.0), (4.0, 15.0)], false);
            }
            Icon::Edit => {
                self.poly(
                    &[
                        (4.0, 20.0),
                        (5.0, 15.0),
                        (16.0, 4.0),
                        (20.0, 8.0),
                        (9.0, 19.0),
                    ],
                    true,
                );
                self.seg((14.0, 6.0), (18.0, 10.0));
                self.seg((5.0, 15.0), (9.0, 19.0));
            }
            Icon::Trash => {
                self.seg((4.0, 7.0), (20.0, 7.0));
                self.poly(&[(9.0, 7.0), (9.0, 4.0), (15.0, 4.0), (15.0, 7.0)], false);
                self.poly(&[(6.2, 7.0), (7.2, 20.6), (16.8, 20.6), (17.8, 7.0)], false);
                self.seg((10.2, 11.0), (10.2, 17.2));
                self.seg((13.8, 11.0), (13.8, 17.2));
            }
            Icon::Star => self.star(12.0, 12.6, 9.0, 3.8, false),
            Icon::StarFilled => self.star(12.0, 12.6, 9.0, 3.8, true),
            Icon::Play => {
                self.filled_poly(&[(7.6, 4.6), (19.4, 12.0), (7.6, 19.4)]);
            }
            Icon::Stop => {
                self.fill_rrect(6.8, 6.8, 17.2, 17.2, 1.6);
            }
            Icon::Pause => {
                self.fill_rrect(6.6, 5.4, 10.2, 18.6, 1.0);
                self.fill_rrect(13.8, 5.4, 17.4, 18.6, 1.0);
            }
            Icon::Download => {
                self.seg((12.0, 3.4), (12.0, 15.2));
                self.poly(&[(7.4, 10.8), (12.0, 15.4), (16.6, 10.8)], false);
                self.poly(
                    &[(4.0, 17.0), (4.0, 20.4), (20.0, 20.4), (20.0, 17.0)],
                    false,
                );
            }
            Icon::Upload => {
                self.seg((12.0, 15.4), (12.0, 3.6));
                self.poly(&[(7.4, 8.0), (12.0, 3.4), (16.6, 8.0)], false);
                self.poly(
                    &[(4.0, 17.0), (4.0, 20.4), (20.0, 20.4), (20.0, 17.0)],
                    false,
                );
            }
            Icon::Save => {
                self.poly(
                    &[
                        (4.2, 4.0),
                        (16.8, 4.0),
                        (20.0, 7.2),
                        (20.0, 20.0),
                        (4.0, 20.0),
                        (4.0, 4.0),
                    ],
                    true,
                );
                self.rrect(8.0, 4.0, 15.0, 9.2, 1.0);
                self.rrect(7.0, 13.2, 17.0, 20.0, 1.0);
            }
            Icon::Copy => {
                self.rrect(8.0, 8.0, 20.0, 20.0, 2.2);
                self.poly(
                    &[
                        (16.0, 8.0),
                        (16.0, 4.0),
                        (4.0, 4.0),
                        (4.0, 16.0),
                        (8.0, 16.0),
                    ],
                    false,
                );
            }
            Icon::Lock => {
                self.rrect(4.8, 10.2, 19.2, 21.0, 2.4);
                self.poly(
                    &[
                        (8.2, 10.2),
                        (8.2, 8.0),
                        (9.6, 5.4),
                        (12.0, 4.4),
                        (14.4, 5.4),
                        (15.8, 8.0),
                        (15.8, 10.2),
                    ],
                    false,
                );
                self.dot(12.0, 14.6, 1.3);
                self.seg((12.0, 15.2), (12.0, 18.0));
            }
            Icon::Key => {
                self.circle(8.0, 12.0, 4.4);
                self.seg((12.4, 12.0), (21.0, 12.0));
                self.seg((18.0, 12.0), (18.0, 16.0));
                self.seg((14.6, 12.0), (14.6, 15.2));
            }
            Icon::Activity => {
                self.poly(
                    &[
                        (2.6, 12.8),
                        (7.2, 12.8),
                        (10.0, 6.8),
                        (13.2, 18.0),
                        (16.0, 10.8),
                        (18.0, 12.8),
                        (21.4, 12.8),
                    ],
                    false,
                );
            }
            Icon::Link => {
                self.poly(
                    &[
                        (10.0, 7.8),
                        (6.4, 7.8),
                        (4.0, 10.2),
                        (4.0, 13.8),
                        (6.4, 16.2),
                        (10.0, 16.2),
                    ],
                    false,
                );
                self.poly(
                    &[
                        (14.0, 7.8),
                        (17.6, 7.8),
                        (20.0, 10.2),
                        (20.0, 13.8),
                        (17.6, 16.2),
                        (14.0, 16.2),
                    ],
                    false,
                );
                self.seg((8.6, 12.0), (15.4, 12.0));
            }
            Icon::Cpu => {
                self.rrect(6.0, 6.0, 18.0, 18.0, 2.0);
                self.rrect(9.4, 9.4, 14.6, 14.6, 1.0);
                for v in [9.0_f32, 12.0, 15.0] {
                    self.seg((v, 2.8), (v, 6.0));
                    self.seg((v, 18.0), (v, 21.2));
                    self.seg((2.8, v), (6.0, v));
                    self.seg((18.0, v), (21.2, v));
                }
            }
            Icon::Memory => {
                self.rrect(3.0, 7.0, 21.0, 17.0, 2.0);
                for v in [7.0_f32, 10.0, 14.0, 17.0] {
                    self.seg((v, 10.2), (v, 13.8));
                }
                self.seg((7.0, 17.0), (7.0, 20.0));
                self.seg((12.0, 17.0), (12.0, 20.0));
                self.seg((17.0, 17.0), (17.0, 20.0));
            }
            Icon::Disk => {
                self.rrect(4.0, 4.8, 20.0, 19.2, 2.2);
                self.seg((4.0, 12.0), (20.0, 12.0));
                self.dot(17.0, 16.0, 1.1);
                self.seg((7.0, 16.0), (12.6, 16.0));
            }
            Icon::GitBranch => {
                self.circle(6.2, 5.0, 2.2);
                self.circle(6.2, 19.0, 2.2);
                self.circle(18.0, 8.2, 2.2);
                self.seg((6.2, 7.2), (6.2, 16.8));
                self.poly(&[(6.2, 13.0), (9.4, 9.4), (15.8, 8.8)], false);
            }
            Icon::Command => {
                self.circle(7.6, 7.6, 2.4);
                self.circle(16.4, 7.6, 2.4);
                self.circle(7.6, 16.4, 2.4);
                self.circle(16.4, 16.4, 2.4);
                self.seg((9.8, 7.6), (14.2, 7.6));
                self.seg((9.8, 16.4), (14.2, 16.4));
                self.seg((7.6, 9.8), (7.6, 14.2));
                self.seg((16.4, 9.8), (16.4, 14.2));
            }
            Icon::Bell => {
                self.poly(
                    &[
                        (6.0, 17.2),
                        (8.0, 15.0),
                        (8.0, 10.4),
                        (9.6, 7.4),
                        (12.0, 6.2),
                        (14.4, 7.4),
                        (16.0, 10.4),
                        (16.0, 15.0),
                        (18.0, 17.2),
                    ],
                    true,
                );
                self.seg((12.0, 3.4), (12.0, 6.0));
                self.dot(12.0, 19.6, 1.3);
            }
            Icon::ChevronDown => {
                self.poly(&[(6.0, 9.0), (12.0, 15.0), (18.0, 9.0)], false);
            }
            Icon::ChevronRight => {
                self.poly(&[(9.0, 6.0), (15.0, 12.0), (9.0, 18.0)], false);
            }
            Icon::ArrowRight => {
                self.seg((3.6, 12.0), (20.4, 12.0));
                self.poly(&[(15.2, 6.8), (20.6, 12.0), (15.2, 17.2)], false);
            }
            Icon::Send => {
                self.poly(
                    &[(3.0, 11.0), (21.0, 3.2), (14.2, 21.0), (11.2, 13.2)],
                    true,
                );
                self.seg((11.2, 13.2), (21.0, 3.2));
            }
            Icon::Clock => {
                self.circle(12.0, 12.0, 9.0);
                self.poly(&[(12.0, 7.0), (12.0, 12.0), (16.2, 14.2)], false);
            }
            Icon::External => {
                self.poly(
                    &[
                        (11.0, 4.0),
                        (4.0, 4.0),
                        (4.0, 20.0),
                        (20.0, 20.0),
                        (20.0, 13.0),
                    ],
                    false,
                );
                self.seg((13.4, 10.6), (21.0, 3.0));
                self.poly(&[(15.4, 3.0), (21.0, 3.0), (21.0, 8.6)], false);
            }
        }
    }
}

/// Paint an icon centered in `rect` at `size` points.
pub fn paint(painter: &egui::Painter, rect: Rect, icon: Icon, size: f32, color: Color32) {
    let target = Rect::from_center_size(rect.center(), Vec2::splat(size));
    Pen::new(painter, target, color).draw(icon);
}

/// Allocate an inline icon of `size` points.
pub fn icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint(ui.painter(), rect, icon, size, color);
    resp
}

/// Brand mark: rounded accent tile with a terminal prompt glyph.
pub fn logo(painter: &egui::Painter, rect: Rect, color: Color32, glyph: Color32) {
    let side = rect.width().min(rect.height());
    let tile = Rect::from_center_size(rect.center(), Vec2::splat(side));
    painter.rect_filled(tile, side * 0.26, color);
    // Subtle highlight strip for depth.
    let shine = Rect::from_min_size(
        Pos2::new(tile.left() + side * 0.10, tile.top() + side * 0.08),
        Vec2::new(side * 0.80, side * 0.34),
    );
    painter.rect_filled(
        shine,
        side * 0.14,
        Color32::from_rgba_unmultiplied(255, 255, 255, 26),
    );
    paint(painter, tile, Icon::Logo, side * 0.72, glyph);
}

/// Brand mark in a normal layout flow; returns the allocated response.
pub fn logo_widget(ui: &mut Ui, size: f32, color: Color32, glyph: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    logo(ui.painter(), rect, color, glyph);
    resp
}

/// Small square icon button with hover/active background; used in pane
/// headers, rows and toolbars.
pub fn icon_button_at(
    ui: &mut Ui,
    rect: Rect,
    icon: Icon,
    tooltip: &str,
    active: bool,
    fg: Color32,
    hover_bg: Color32,
) -> Response {
    let resp = ui.interact(
        rect,
        ui.id().with((
            "icon_btn",
            icon as u8,
            rect.left().to_bits(),
            rect.top().to_bits(),
        )),
        Sense::click(),
    );
    let hovered = resp.hovered();
    let color = if active {
        Color32::WHITE
    } else if hovered {
        ui.visuals().widgets.hovered.fg_stroke.color
    } else {
        fg
    };
    if active || hovered {
        ui.painter().rect_filled(rect, 5.0, hover_bg);
    }
    paint(
        ui.painter(),
        rect,
        icon,
        (rect.width().min(rect.height()) * 0.62).clamp(11.0, 18.0),
        color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.on_hover_text(tooltip)
}

/// Inline icon button that allocates its own `size`×`size` cell.
pub fn icon_button(
    ui: &mut Ui,
    icon: Icon,
    size: f32,
    tooltip: &str,
    fg: Color32,
    hover_bg: Color32,
) -> Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    icon_button_at(ui, rect, icon, tooltip, false, fg, hover_bg)
}

/// A labelled button with a leading vector icon (replaces text-only buttons).
pub struct LabelButton<'a> {
    icon: Icon,
    label: &'a str,
    fg: Color32,
    fill: Option<Color32>,
    width: Option<f32>,
    height: f32,
    text_size: f32,
    icon_size: f32,
    strong: bool,
    rounding: f32,
    frame: bool,
}

impl<'a> LabelButton<'a> {
    pub fn new(icon: Icon, label: &'a str, fg: Color32) -> Self {
        Self {
            icon,
            label,
            fg,
            fill: None,
            width: None,
            height: 27.0,
            text_size: 11.5,
            icon_size: 14.0,
            strong: false,
            rounding: 6.0,
            frame: true,
        }
    }

    pub fn fill(mut self, color: Color32) -> Self {
        self.fill = Some(color);
        self.frame = true;
        self
    }

    pub fn width(mut self, width: f32) -> Self {
        self.width = Some(width);
        self
    }

    pub fn height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    pub fn text_size(mut self, size: f32) -> Self {
        self.text_size = size;
        self
    }

    pub fn icon_size(mut self, size: f32) -> Self {
        self.icon_size = size;
        self
    }

    pub fn strong(mut self) -> Self {
        self.strong = true;
        self
    }

    pub fn rounding(mut self, rounding: f32) -> Self {
        self.rounding = rounding;
        self
    }

    pub fn frame(mut self, frame: bool) -> Self {
        self.frame = frame;
        self
    }
}

fn lighten(c: Color32, amount: f32) -> Color32 {
    let mix = |v: u8| -> u8 {
        (v as f32 + (255.0 - v as f32) * amount)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(mix(c.r()), mix(c.g()), mix(c.b()), c.a())
}

/// Draw a labelled icon button and return its response.
pub fn label_button(ui: &mut Ui, b: LabelButton<'_>) -> Response {
    let text_color = b.fg;
    let font = FontId::proportional(b.text_size);
    let galley = ui
        .painter()
        .layout_no_wrap(b.label.to_string(), font, text_color);
    let content_w = b.icon_size + 6.0 + galley.size().x;
    let pad_x = if b.frame { 11.0 } else { 6.0 };
    let width = b.width.unwrap_or(content_w + pad_x * 2.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, b.height), Sense::click());
    let hovered = resp.hovered();
    if b.frame || hovered {
        let bg = if let Some(fill) = b.fill {
            if hovered { lighten(fill, 0.12) } else { fill }
        } else if hovered {
            ui.visuals().widgets.hovered.weak_bg_fill
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, b.rounding, bg);
    }
    let fg = text_color;
    let content_x = if b.width.is_some() {
        rect.center().x - content_w * 0.5
    } else {
        rect.left() + pad_x
    };
    let icon_center = Pos2::new(content_x + b.icon_size * 0.5, rect.center().y);
    paint(
        ui.painter(),
        Rect::from_center_size(icon_center, Vec2::splat(b.icon_size)),
        b.icon,
        b.icon_size,
        fg,
    );
    let _ = b.strong;
    let text_pos = Pos2::new(
        content_x + b.icon_size + 6.0,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(text_pos, galley, fg);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Toolbar menu button with an icon painted in the leading padding.
pub fn menu_button<R>(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    fg: Color32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    let out = ui.menu_button(format!("      {label}"), add_contents);
    let rect = out.response.rect;
    let color = if out.response.hovered() {
        ui.visuals().widgets.hovered.fg_stroke.color
    } else {
        fg
    };
    let center = Pos2::new(rect.left() + 13.0, rect.center().y);
    paint(
        ui.painter(),
        Rect::from_center_size(center, Vec2::splat(13.0)),
        icon,
        13.0,
        color,
    );
    out
}

/// Menu row with an icon and label; call after checking `.clicked()`.
pub fn menu_item(ui: &mut Ui, icon: Icon, label: &str, fg: Color32) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.5), fg);
    let width = (galley.size().x + 56.0).max(210.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.painter()
            .rect_filled(rect, 5.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    let color = if hovered {
        ui.visuals().widgets.hovered.fg_stroke.color
    } else {
        fg
    };
    paint(
        ui.painter(),
        Rect::from_center_size(
            Pos2::new(rect.left() + 15.0, rect.center().y),
            Vec2::splat(14.0),
        ),
        icon,
        14.0,
        color,
    );
    ui.painter().galley(
        Pos2::new(rect.left() + 32.0, rect.center().y - galley.size().y * 0.5),
        galley,
        color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}
