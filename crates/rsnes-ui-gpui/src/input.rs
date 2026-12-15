//! 键盘 → 手柄按键映射（M4 默认布局）。

use rsnes_core::Button;

/// 把 GPUI keystroke 的 key 名映射为手柄按键。
/// 方向键 / Z=A / X=B / Enter=Start / Shift=Select。
pub fn key_to_button(key: &str) -> Option<Button> {
    match key {
        "z" => Some(Button::A),
        "x" => Some(Button::B),
        "enter" => Some(Button::Start),
        "shift" => Some(Button::Select),
        "up" => Some(Button::Up),
        "down" => Some(Button::Down),
        "left" => Some(Button::Left),
        "right" => Some(Button::Right),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_game_buttons() {
        assert_eq!(key_to_button("z"), Some(Button::A));
        assert_eq!(key_to_button("x"), Some(Button::B));
        assert_eq!(key_to_button("enter"), Some(Button::Start));
        assert_eq!(key_to_button("shift"), Some(Button::Select));
        assert_eq!(key_to_button("up"), Some(Button::Up));
        assert_eq!(key_to_button("down"), Some(Button::Down));
        assert_eq!(key_to_button("left"), Some(Button::Left));
        assert_eq!(key_to_button("right"), Some(Button::Right));
    }

    #[test]
    fn ignores_non_game_keys() {
        assert_eq!(key_to_button("q"), None);
        assert_eq!(key_to_button("o"), None);
        assert_eq!(key_to_button(""), None);
    }
}
