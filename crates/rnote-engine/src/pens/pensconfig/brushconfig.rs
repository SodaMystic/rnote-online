// Imports
use crate::store::chrono_comp::StrokeLayer;
use rand::{RngExt, SeedableRng};
use rnote_compose::Style;
use rnote_compose::builders::PenPathBuilderType;
use rnote_compose::style::PressureCurve;
use rnote_compose::style::smooth::SmoothOptions;
use rnote_compose::style::textured::TexturedOptions;
use serde::{Deserialize, Serialize};

#[derive(
    Debug,
    Copy,
    Clone,
    Eq,
    PartialEq,
    Serialize,
    Deserialize,
    num_derive::FromPrimitive,
    num_derive::ToPrimitive,
)]
#[serde(rename = "brush_style")]
pub enum BrushStyle {
    #[serde(rename = "marker")]
    Marker = 0,
    #[serde(rename = "solid")]
    Solid,
    #[serde(rename = "textured")]
    Textured,
}

impl Default for BrushStyle {
    fn default() -> Self {
        Self::Solid
    }
}

impl TryFrom<u32> for BrushStyle {
    type Error = anyhow::Error;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        num_traits::FromPrimitive::from_u32(value).ok_or_else(|| {
            anyhow::anyhow!("BrushStyle try_from::<u32>() for value {} failed", value)
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename = "marker_options")]
pub struct MarkerOptions(SmoothOptions);

impl Default for MarkerOptions {
    fn default() -> Self {
        let mut options = SmoothOptions::default();
        options.pressure_curve = PressureCurve::Const;
        options.stroke_width = 12.0;

        Self(options)
    }
}

impl std::ops::Deref for MarkerOptions {
    type Target = SmoothOptions;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for MarkerOptions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename = "solid_options")]
pub struct SolidOptions(SmoothOptions);

impl Default for SolidOptions {
    fn default() -> Self {
        Self(SmoothOptions::default())
    }
}

impl std::ops::Deref for SolidOptions {
    type Target = SmoothOptions;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for SolidOptions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

fn default_marker_opacity() -> f64 {
    BrushConfig::MARKER_OPACITY_DEFAULT
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename = "brush_config")]
pub struct BrushConfig {
    #[serde(rename = "builder_type")]
    pub builder_type: PenPathBuilderType,
    #[serde(rename = "style")]
    pub style: BrushStyle,
    #[serde(rename = "marker_opacity", default = "default_marker_opacity")]
    pub marker_opacity: f64,
    #[serde(rename = "marker_options")]
    pub marker_options: MarkerOptions,
    #[serde(rename = "solid_options")]
    pub solid_options: SolidOptions,
    #[serde(rename = "textured_options")]
    pub textured_options: TexturedOptions,
}

impl Default for BrushConfig {
    fn default() -> Self {
        Self {
            builder_type: PenPathBuilderType::default(),
            style: BrushStyle::default(),
            marker_opacity: Self::MARKER_OPACITY_DEFAULT,
            marker_options: MarkerOptions::default(),
            solid_options: SolidOptions::default(),
            textured_options: TexturedOptions::default(),
        }
    }
}

impl BrushConfig {
    pub const STROKE_WIDTH_MIN: f64 = 0.1;
    pub const STROKE_WIDTH_MAX: f64 = 500.0;
    pub const MARKER_OPACITY_MIN: f64 = 0.05;
    /// Kept below the 0.99 legacy opaque highlighter threshold so user-selected
    /// marker opacity always renders directly without being forced down to 0.45.
    pub const MARKER_OPACITY_MAX: f64 = 0.98;
    pub const MARKER_OPACITY_DEFAULT: f64 = 0.45;

    pub(crate) fn layer_for_current_options(&self) -> StrokeLayer {
        match &self.style {
            BrushStyle::Marker => StrokeLayer::Highlighter,
            BrushStyle::Solid | BrushStyle::Textured => StrokeLayer::UserLayer(0),
        }
    }

    /// A new seed for new shapes
    pub(crate) fn new_style_seeds(&mut self) {
        let seed = Some(rand_pcg::Pcg64::from_rng(&mut rand::rng()).random());
        self.textured_options.seed = seed;
    }

    pub(crate) fn style_for_current_options(&self) -> Style {
        match &self.style {
            BrushStyle::Marker => {
                let MarkerOptions(mut options) = self.marker_options.clone();
                let opacity = if self.marker_opacity.is_finite() {
                    self.marker_opacity
                } else {
                    Self::MARKER_OPACITY_DEFAULT
                }
                .clamp(Self::MARKER_OPACITY_MIN, Self::MARKER_OPACITY_MAX);
                if let Some(ref mut c) = options.stroke_color {
                    c.a = opacity;
                }
                if let Some(ref mut c) = options.fill_color
                    && c.a > 0.0
                {
                    c.a = opacity;
                }

                Style::Smooth(options)
            }
            BrushStyle::Solid => {
                let SolidOptions(options) = self.solid_options.clone();

                Style::Smooth(options)
            }
            BrushStyle::Textured => {
                let options = self.textured_options.clone();

                Style::Textured(options)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rnote_compose::Color;

    #[test]
    fn marker_opacity_clamps_below_legacy_opaque_threshold() {
        let mut config = BrushConfig {
            style: BrushStyle::Marker,
            marker_opacity: 1.0,
            ..Default::default()
        };
        config.marker_options.stroke_color = Some(Color::BLACK);
        config.marker_options.fill_color = Some(Color::BLACK);

        let style = config.style_for_current_options();
        let stroke_a = style.stroke_color().unwrap().a;
        let fill_a = style.fill_color().unwrap().a;

        assert_eq!(stroke_a, BrushConfig::MARKER_OPACITY_MAX);
        assert_eq!(fill_a, BrushConfig::MARKER_OPACITY_MAX);
        assert!(stroke_a < 0.99);

        config.marker_opacity = f64::NAN;
        let nan_style = config.style_for_current_options();
        assert_eq!(
            nan_style.stroke_color().unwrap().a,
            BrushConfig::MARKER_OPACITY_DEFAULT
        );
    }
}
