//! Rendu de texte sur une grille de cellules de largeur fixe, comme une
//! console : chaque caractère occupe exactement une cellule, quelle que soit
//! la police qui fournit son glyphe. Les traits de cadre (U+2500–257F) et les
//! blocs (U+2580–259F), absents de Topaz, sont dessinés directement plutôt
//! que pris dans une police de secours de largeur différente : les tableaux
//! en semi-graphique (fichiers DOS, FILE_ID.DIZ, NFO...) restent alignés et
//! leurs traits se raccordent d'une cellule à l'autre.

use egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Stroke, Vec2};

/// Largeur d'une tabulation, en cellules.
const TAB_WIDTH: usize = 8;

/// Développe les tabulations en espaces et renvoie les caractères à placer,
/// un par cellule.
pub fn cells(line: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(line.len());
    for ch in line.chars() {
        if ch == '\t' {
            let pad = TAB_WIDTH - out.len() % TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', pad));
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

/// Taille d'une cellule pour `font` : largeur d'un caractère de la police
/// principale (Topaz, à chasse fixe) et hauteur de ligne.
pub fn cell_size(ctx: &egui::Context, font: &FontId) -> Vec2 {
    ctx.fonts_mut(|f| Vec2::new(f.glyph_width(font, 'M'), f.row_height(font)))
}

/// Peint `cells` à partir de `origin` (coin haut-gauche de la première cellule).
pub fn paint_cells(painter: &Painter, origin: Pos2, cell: Vec2, cells: &[char], font: &FontId, color: Color32) {
    for (col, &ch) in cells.iter().enumerate() {
        if ch == ' ' {
            continue;
        }
        let rect = Rect::from_min_size(origin + Vec2::new(col as f32 * cell.x, 0.0), cell);
        if !paint_box_drawing(painter, rect, ch, color) && !paint_block(painter, rect, ch, color) {
            painter.text(rect.center(), Align2::CENTER_CENTER, ch, font.clone(), color);
        }
    }
}

/// Trait dans une direction : 0 aucun, 1 simple, 2 double.
type Arms = [u8; 4]; // haut, bas, gauche, droite

/// Branches des caractères de cadre de la page de code 437.
fn box_arms(ch: char) -> Option<Arms> {
    Some(match ch {
        '─' => [0, 0, 1, 1],
        '│' => [1, 1, 0, 0],
        '┌' => [0, 1, 0, 1],
        '┐' => [0, 1, 1, 0],
        '└' => [1, 0, 0, 1],
        '┘' => [1, 0, 1, 0],
        '├' => [1, 1, 0, 1],
        '┤' => [1, 1, 1, 0],
        '┬' => [0, 1, 1, 1],
        '┴' => [1, 0, 1, 1],
        '┼' => [1, 1, 1, 1],
        '═' => [0, 0, 2, 2],
        '║' => [2, 2, 0, 0],
        '╔' => [0, 2, 0, 2],
        '╗' => [0, 2, 2, 0],
        '╚' => [2, 0, 0, 2],
        '╝' => [2, 0, 2, 0],
        '╠' => [2, 2, 0, 2],
        '╣' => [2, 2, 2, 0],
        '╦' => [0, 2, 2, 2],
        '╩' => [2, 0, 2, 2],
        '╬' => [2, 2, 2, 2],
        '╒' => [0, 1, 0, 2],
        '╓' => [0, 2, 0, 1],
        '╕' => [0, 1, 2, 0],
        '╖' => [0, 2, 1, 0],
        '╘' => [1, 0, 0, 2],
        '╙' => [2, 0, 0, 1],
        '╛' => [1, 0, 2, 0],
        '╜' => [2, 0, 1, 0],
        '╞' => [1, 1, 0, 2],
        '╟' => [2, 2, 0, 1],
        '╡' => [1, 1, 2, 0],
        '╢' => [2, 2, 1, 0],
        '╤' => [0, 1, 2, 2],
        '╥' => [0, 2, 1, 1],
        '╧' => [1, 0, 2, 2],
        '╨' => [2, 0, 1, 1],
        '╪' => [1, 1, 2, 2],
        '╫' => [2, 2, 1, 1],
        _ => return None,
    })
}

/// Dessine un caractère de cadre : chaque branche va du centre au bord de la
/// cellule ; une branche double est faite de deux traits parallèles, que l'on
/// raccourcit ou prolonge vers le centre selon ce qui arrive sur le côté
/// (rien, trait simple, trait double) pour que les angles se ferment proprement.
fn paint_box_drawing(painter: &Painter, rect: Rect, ch: char, color: Color32) -> bool {
    let Some([up, down, left, right]) = box_arms(ch) else {
        return false;
    };
    let c = rect.center();
    let stroke = Stroke::new((rect.width() / 8.0).max(1.0), color);
    let g = (rect.width() / 5.0).max(1.5); // demi-écart d'un trait double
    // Avancée vers le centre d'un des deux traits d'une branche double,
    // selon les branches perpendiculaires (`cross`, la plus forte des deux) et
    // celle qui se trouve du côté de ce trait (`side`) :
    // - face à des doubles, il rejoint le trait extérieur (côté vide) ou
    //   s'arrête sur le trait intérieur (côté occupé) ;
    // - face à un simple, il s'arrête sur lui, au centre ;
    // - sans rien en travers, il traverse.
    let reach = |side: u8, cross: u8| match (cross, side) {
        (2, 0) => g,
        (2, _) => -g,
        (1, _) => 0.0,
        _ => g,
    };
    // Un trait simple va jusqu'au centre, ou jusqu'au trait extérieur d'une
    // branche double perpendiculaire.
    let single_reach = |a: u8, b: u8| if a.max(b) == 2 { g } else { 0.0 };

    // Branches horizontales (gauche/droite).
    for (arm, dir) in [(left, -1.0f32), (right, 1.0)] {
        let edge = if dir < 0.0 { rect.left() } else { rect.right() };
        match arm {
            1 => {
                let e = single_reach(up, down);
                painter.line_segment([Pos2::new(c.x - dir * e, c.y), Pos2::new(edge, c.y)], stroke);
            }
            2 => {
                for (offset, side) in [(-g, up), (g, down)] {
                    let e = reach(side, up.max(down));
                    painter.line_segment([Pos2::new(c.x - dir * e, c.y + offset), Pos2::new(edge, c.y + offset)], stroke);
                }
            }
            _ => {}
        }
    }
    // Branches verticales (haut/bas).
    for (arm, dir) in [(up, -1.0f32), (down, 1.0)] {
        let edge = if dir < 0.0 { rect.top() } else { rect.bottom() };
        match arm {
            1 => {
                let e = single_reach(left, right);
                painter.line_segment([Pos2::new(c.x, c.y - dir * e), Pos2::new(c.x, edge)], stroke);
            }
            2 => {
                for (offset, side) in [(-g, left), (g, right)] {
                    let e = reach(side, left.max(right));
                    painter.line_segment([Pos2::new(c.x + offset, c.y - dir * e), Pos2::new(c.x + offset, edge)], stroke);
                }
            }
            _ => {}
        }
    }
    true
}

/// Dessine les blocs pleins, demi-blocs et trames (░▒▓) en rectangles qui
/// remplissent exactement la cellule, pour que les logos en blocs soient
/// continus.
fn paint_block(painter: &Painter, rect: Rect, ch: char, color: Color32) -> bool {
    let (min, max) = (rect.min, rect.max);
    let mid = rect.center();
    let (area, alpha) = match ch {
        '█' => (rect, 1.0),
        '▀' => (Rect::from_min_max(min, Pos2::new(max.x, mid.y)), 1.0),
        '▄' => (Rect::from_min_max(Pos2::new(min.x, mid.y), max), 1.0),
        '▌' => (Rect::from_min_max(min, Pos2::new(mid.x, max.y)), 1.0),
        '▐' => (Rect::from_min_max(Pos2::new(mid.x, min.y), max), 1.0),
        '░' => (rect, 0.25),
        '▒' => (rect, 0.5),
        '▓' => (rect, 0.75),
        '■' => (Rect::from_center_size(mid, Vec2::splat(rect.width() * 0.6)), 1.0),
        _ => return false,
    };
    painter.rect_filled(area, 0.0, color.gamma_multiply(alpha));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_expand_to_the_next_stop() {
        assert_eq!(cells("ab\tc").len(), 9);
        assert_eq!(cells("\t").len(), TAB_WIDTH);
    }

    #[test]
    fn every_cp437_box_character_is_drawn() {
        for ch in "─│┌┐└┘├┤┬┴┼═║╔╗╚╝╠╣╦╩╬╒╓╕╖╘╙╛╜╞╟╡╢╤╥╧╨╪╫".chars() {
            assert!(box_arms(ch).is_some(), "{ch}");
        }
    }
}
