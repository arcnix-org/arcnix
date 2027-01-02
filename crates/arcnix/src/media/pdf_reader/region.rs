//! One disposable overlay for the visible part of a magnified PDF page.
use hayro::hayro_interpret::util::TransformExt;
use hayro::kurbo::Affine;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use syntra_pdf_core::hayro;

use super::{preview, resources};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub(super) page: usize,
    full: [u32; 2],
    origin: [u32; 2],
    size: [u32; 2],
}

impl Region {
    pub(super) fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split(':');
        let page = parts.next()?.parse().ok()?;
        let mut pair = || {
            Some([
                parts.next()?.parse::<u32>().ok()?,
                parts.next()?.parse::<u32>().ok()?,
            ])
        };
        let full = pair()?;
        let origin = pair()?;
        let size = pair()?;
        if parts.next().is_some()
            || page == 0
            || (0..2).any(|i| {
                full[i] > 65536 || size[i] == 0 || origin[i].saturating_add(size[i]) > full[i]
            })
        {
            return None;
        }
        Some(Self {
            page,
            full,
            origin,
            size,
        })
    }

    pub(super) fn improves(self, base: usize) -> bool {
        u64::from(self.resolution()[0]) * u64::from(self.full[0])
            > base as u64 * u64::from(self.size[0])
    }

    pub(super) fn style(self) -> glory::style::Style {
        use glory::style::{Length, Style};
        let pct = |n: u32, i: usize| Length::Percent(100. * f64::from(n) / f64::from(self.full[i]));
        Style::new()
            .left(pct(self.origin[0], 0))
            .top(pct(self.origin[1], 1))
            .width(pct(self.size[0], 0))
            .height(pct(self.size[1], 1))
    }

    fn resolution(self) -> [u16; 2] {
        // Leave headroom under the asset limit even for incompressible RGBA.
        let [w, h] = self.size.map(f64::from);
        let ratio = 1.0_f64
            .min(4096. / w.max(h))
            .min((1_500_000. / (w * h)).sqrt());
        [w, h].map(|x| (x * ratio).max(1.) as u16)
    }

    pub(super) fn rasterize<'a>(
        self,
        page: &'a hayro::hayro_syntax::page::Page<'a>,
        cache: &hayro::RenderCache<'a>,
        active: impl Fn() -> bool,
    ) -> Option<Pixmap> {
        let (pw, ph) = page.render_dimensions();
        let [w, h] = self.resolution();
        let [sx, sy] = [
            f64::from(w) / f64::from(self.size[0]),
            f64::from(h) / f64::from(self.size[1]),
        ];
        let transform = Affine::scale_non_uniform(sx, sy)
            * Affine::translate((-f64::from(self.origin[0]), -f64::from(self.origin[1])))
            * Affine::scale_non_uniform(
                f64::from(self.full[0]) / f64::from(pw),
                f64::from(self.full[1]) / f64::from(ph),
            )
            * page.initial_transform(true).to_kurbo();
        let mut ctx = RenderContext::new(w, h);
        hayro::render_into(
            page,
            cache,
            &Default::default(),
            &Default::default(),
            &mut ctx,
            transform,
        );
        if !active() {
            return None;
        }
        ctx.flush();
        let mut pixels = Pixmap::new(w, h);
        ctx.render_with(
            &mut pixels,
            &mut Resources::default(),
            RasterizerSettings {
                target_init: TargetInit::Clear(hayro::vello_cpu::color::palette::css::WHITE),
                ..Default::default()
            },
        );
        active().then_some(pixels)
    }

    pub(super) fn encode(
        pixels: Pixmap,
        budget: &resources::Budget,
        active: impl Fn() -> bool,
    ) -> Option<preview::Preview<resources::Lease>> {
        if !active() {
            return None;
        }
        let bytes = pixels.into_png().ok()?;
        if !active() {
            return None;
        }
        let lease = budget.page(bytes.len())?;
        preview::Preview::register(bytes, "image/png", lease).ok()
    }

    #[cfg(test)]
    pub(super) fn render<'a>(
        self,
        page: &'a hayro::hayro_syntax::page::Page<'a>,
        cache: &hayro::RenderCache<'a>,
        budget: &resources::Budget,
        active: impl Fn() -> bool,
    ) -> Option<preview::Preview<resources::Lease>> {
        let pixels = self.rasterize(page, cache, &active)?;
        Self::encode(pixels, budget, active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn viewport_coordinates_are_bounded_before_render() {
        for bad in [
            "0:2:2:0:0:1:1",
            "1:2:2:0:0:0:1",
            "1:2:2:1:1:2:2",
            "1:2:2:4294967295:0:2:2",
            "1:1:1:0:0:1:1:2",
        ] {
            assert!(Region::parse(bad).is_none());
        }
        let [w, h] = Region::parse("1:6000:6000:0:0:6000:6000")
            .unwrap()
            .resolution();
        assert!(u32::from(w) * u32::from(h) <= 1_500_000);
    }
}
