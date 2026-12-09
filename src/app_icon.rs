pub(crate) const SVG: &[u8] = include_bytes!("../packaging/linux/io.github.mbaksa.NotAnotherVideoPlayer.svg");

pub(crate) const PNGS: &[(u32, &[u8])] = &[
    (16, include_bytes!("../packaging/icons/navp-16.png")),
    (22, include_bytes!("../packaging/icons/navp-22.png")),
    (24, include_bytes!("../packaging/icons/navp-24.png")),
    (32, include_bytes!("../packaging/icons/navp-32.png")),
    (48, include_bytes!("../packaging/icons/navp-48.png")),
    (64, include_bytes!("../packaging/icons/navp-64.png")),
    (128, include_bytes!("../packaging/icons/navp-128.png")),
    (256, include_bytes!("../packaging/icons/navp-256.png")),
    (512, include_bytes!("../packaging/icons/navp-512.png")),
    (1024, include_bytes!("../packaging/icons/navp-1024.png")),
];

pub(crate) fn png_at_least(size: u32) -> &'static [u8] {
    PNGS[PNGS.partition_point(|(pixels, _)| *pixels < size).min(PNGS.len() - 1)].1
}
