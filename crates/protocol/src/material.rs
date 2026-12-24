#![forbid(unsafe_code)]
//! Part materials: one material type shared by part metadata (`PartBody::material`,
//! `SavedStudioTab::part_materials`, `ClientRequest::SetPartMaterial`) and simulation studies
//! (`SimMaterial` is this type), so a study body can default to its part's material.
//!
//! Units: density g/cm^3, Young's modulus / yield / ultimate strength MPa (= N/mm^2).
//! [`PartMaterial::density_t_mm3`] gives the density consistent with mm, N and MPa.

use serde::{Deserialize, Serialize};

/// Linear elastic isotropic material with strength limits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartMaterial {
    /// Display name. A material edited away from a library entry is a custom material of
    /// that part (the client names it).
    pub name: String,
    /// g/cm^3 (mass properties, gravity loads).
    pub density_g_cm3: f64,
    /// Young's modulus, MPa.
    pub youngs_modulus_mpa: f64,
    /// Poisson's ratio (`0 <= nu < 0.5`).
    pub poisson_ratio: f64,
    /// Yield strength, MPa (safety factor = yield / von Mises).
    pub yield_strength_mpa: f64,
    /// Ultimate tensile strength, MPa (`>= yield`).
    pub ultimate_strength_mpa: f64,
}

/// `(name, density g/cm^3, E MPa, nu, yield MPa, ultimate MPa)` of the built-in library.
/// Typical room-temperature handbook values (metals in their common temper, plastics
/// unfilled / injection moulded).
const LIBRARY: [(&str, f64, f64, f64, f64, f64); 16] = [
    ("Aluminum 6061", 2.70, 68_900.0, 0.33, 276.0, 310.0),
    ("Aluminum 7075", 2.81, 71_700.0, 0.33, 503.0, 572.0),
    ("Steel S235", 7.85, 210_000.0, 0.30, 235.0, 360.0),
    ("Steel S355", 7.85, 210_000.0, 0.30, 355.0, 470.0),
    ("Steel 1045", 7.85, 205_000.0, 0.29, 310.0, 565.0),
    ("Stainless Steel 304", 8.00, 193_000.0, 0.29, 215.0, 505.0),
    ("Stainless Steel 316", 8.00, 193_000.0, 0.30, 205.0, 515.0),
    ("Titanium Ti-6Al-4V", 4.43, 113_800.0, 0.34, 880.0, 950.0),
    ("Brass C360", 8.50, 97_000.0, 0.31, 310.0, 385.0),
    ("Copper C110", 8.94, 115_000.0, 0.33, 69.0, 220.0),
    ("ABS", 1.05, 2_300.0, 0.35, 40.0, 44.0),
    ("PLA", 1.24, 3_500.0, 0.36, 60.0, 65.0),
    ("PETG", 1.27, 2_100.0, 0.38, 50.0, 53.0),
    ("Nylon PA6", 1.14, 2_800.0, 0.39, 70.0, 80.0),
    ("POM (Acetal)", 1.41, 2_900.0, 0.35, 65.0, 70.0),
    ("Polycarbonate", 1.20, 2_400.0, 0.37, 62.0, 70.0),
];

impl PartMaterial {
    /// The built-in material library, in display order.
    pub fn library() -> Vec<PartMaterial> {
        LIBRARY
            .iter()
            .map(|&(name, density_g_cm3, youngs_modulus_mpa, poisson_ratio, yield_strength_mpa, ultimate_strength_mpa)| {
                PartMaterial {
                    name: name.to_string(),
                    density_g_cm3,
                    youngs_modulus_mpa,
                    poisson_ratio,
                    yield_strength_mpa,
                    ultimate_strength_mpa,
                }
            })
            .collect()
    }

    /// The library material named `name` (exact match).
    pub fn library_material(name: &str) -> Option<PartMaterial> {
        Self::library().into_iter().find(|m| m.name == name)
    }

    /// Library "Steel S235" (structural steel).
    pub fn steel() -> Self {
        Self::library_material("Steel S235").expect("library entry")
    }

    /// Library "Aluminum 6061".
    pub fn aluminum_6061() -> Self {
        Self::library_material("Aluminum 6061").expect("library entry")
    }

    /// Library "ABS".
    pub fn abs() -> Self {
        Self::library_material("ABS").expect("library entry")
    }

    /// Density in tonne/mm^3, the mass unit consistent with mm, N and MPa.
    pub fn density_t_mm3(&self) -> f64 {
        self.density_g_cm3 * 1e-9
    }

    /// `None` when valid, else why not.
    pub fn problem(&self) -> Option<String> {
        if self.name.trim().is_empty() {
            return Some("Material name must not be empty".into());
        }
        if !(self.density_g_cm3.is_finite() && self.density_g_cm3 > 0.0) {
            return Some(format!("Material \"{}\": density must be positive", self.name));
        }
        if !(self.youngs_modulus_mpa.is_finite() && self.youngs_modulus_mpa > 0.0) {
            return Some(format!("Material \"{}\": Young's modulus must be positive", self.name));
        }
        if !(self.poisson_ratio.is_finite() && (0.0..0.5).contains(&self.poisson_ratio)) {
            return Some(format!("Material \"{}\": Poisson's ratio must be in [0, 0.5)", self.name));
        }
        if !(self.yield_strength_mpa.is_finite() && self.yield_strength_mpa > 0.0) {
            return Some(format!("Material \"{}\": yield strength must be positive", self.name));
        }
        if !(self.ultimate_strength_mpa.is_finite() && self.ultimate_strength_mpa >= self.yield_strength_mpa) {
            return Some(format!("Material \"{}\": ultimate strength must not be below the yield strength", self.name));
        }
        None
    }
}

