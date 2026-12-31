fn main() {
    println!("cargo:rerun-if-changed=res/res.rc");
    println!("cargo:rerun-if-changed=res/res.h");
    for icon in [
        "res/azookey.ico",
        "res/kana_black.ico",
        "res/latin_black.ico",
        "res/kana_white.ico",
        "res/latin_white.ico",
        "res/kana_black_update.ico",
        "res/latin_black_update.ico",
        "res/kana_white_update.ico",
        "res/latin_white_update.ico",
    ] {
        println!("cargo:rerun-if-changed={icon}");
    }
    let _ = embed_resource::compile("res/res.rc", embed_resource::NONE);
}
