//! Physical key codes used on the wire, from Linux's `input-event-codes.h`.
//!
//! Linux agents use these as they are. Other platforms map them to their own codes.

/// Highest code accepted from a viewer. Covers every key on a keyboard and excludes the button and
/// absolute-axis ranges that share the same number space.
pub const MAX_KEY: u16 = 0xff;

macro_rules! keys {
    ($($name:ident = $code:literal),* $(,)?) => { $(pub const $name: u16 = $code;)* };
}

keys! {
    ESC = 1, NUM_1 = 2, NUM_2 = 3, NUM_3 = 4, NUM_4 = 5, NUM_5 = 6, NUM_6 = 7, NUM_7 = 8,
    NUM_8 = 9, NUM_9 = 10, NUM_0 = 11, MINUS = 12, EQUAL = 13, BACKSPACE = 14, TAB = 15,
    Q = 16, W = 17, E = 18, R = 19, T = 20, Y = 21, U = 22, I = 23, O = 24, P = 25,
    LEFT_BRACE = 26, RIGHT_BRACE = 27, ENTER = 28, LEFT_CTRL = 29,
    A = 30, S = 31, D = 32, F = 33, G = 34, H = 35, J = 36, K = 37, L = 38,
    SEMICOLON = 39, APOSTROPHE = 40, GRAVE = 41, LEFT_SHIFT = 42, BACKSLASH = 43,
    Z = 44, X = 45, C = 46, V = 47, B = 48, N = 49, M = 50,
    COMMA = 51, DOT = 52, SLASH = 53, RIGHT_SHIFT = 54, KP_ASTERISK = 55, LEFT_ALT = 56,
    SPACE = 57, CAPS_LOCK = 58,
    F1 = 59, F2 = 60, F3 = 61, F4 = 62, F5 = 63, F6 = 64, F7 = 65, F8 = 66, F9 = 67, F10 = 68,
    NUM_LOCK = 69, SCROLL_LOCK = 70,
    KP_7 = 71, KP_8 = 72, KP_9 = 73, KP_MINUS = 74, KP_4 = 75, KP_5 = 76, KP_6 = 77, KP_PLUS = 78,
    KP_1 = 79, KP_2 = 80, KP_3 = 81, KP_0 = 82, KP_DOT = 83,
    INTL_BACKSLASH = 86, F11 = 87, F12 = 88, INTL_RO = 89, CONVERT = 92, KANA = 93, NON_CONVERT = 94,
    KP_ENTER = 96, RIGHT_CTRL = 97, KP_SLASH = 98, PRINT_SCREEN = 99, RIGHT_ALT = 100,
    HOME = 102, UP = 103, PAGE_UP = 104, LEFT = 105, RIGHT = 106, END = 107, DOWN = 108,
    PAGE_DOWN = 109, INSERT = 110, DELETE = 111, MUTE = 113, VOLUME_DOWN = 114, VOLUME_UP = 115,
    KP_EQUAL = 117, PAUSE = 119, KP_COMMA = 121, INTL_YEN = 124, LEFT_META = 125, RIGHT_META = 126,
    MENU = 127, NEXT_TRACK = 163, PLAY_PAUSE = 164, PREV_TRACK = 165, STOP_TRACK = 166,
    F13 = 183, F14 = 184, F15 = 185, F16 = 186, F17 = 187, F18 = 188, F19 = 189, F20 = 190,
    F21 = 191, F22 = 192, F23 = 193, F24 = 194,
}
