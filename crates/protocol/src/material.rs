#![forbid(unsafe_code)]
//! Part materials: one material type shared by part metadata (`PartBody::material`,
//! `SavedStudioTab::part_materials`, `ClientRequest::SetPartMaterial`) and simulation studies
//! (`SimMaterial` is this type), so a study body can default to its part's material.
//!
//! Units: density g/cm^3, Young's modulus / yield / ultimate strength MPa (= N/mm^2).
//! [`PartMaterial::density_t_mm3`] gives the density consistent with mm, N and MPa.

use serde::{Deserialize, Serialize};

/// Linear elastic isotropic material with strength limits. Only the name and the density are
/// needed; the values for simulations are 0 where they are not known.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartMaterial {
    /// Display name. A material edited away from a library entry is a custom material of
    /// that part (the client names it).
    pub name: String,
    /// g/cm^3 (mass properties, gravity loads).
    pub density_g_cm3: f64,
    /// Young's modulus, MPa; 0 = not known, no simulation.
    #[serde(default)]
    pub youngs_modulus_mpa: f64,
    /// Poisson's ratio (`0 <= nu < 0.5`).
    #[serde(default)]
    pub poisson_ratio: f64,
    /// Yield strength, MPa (safety factor = yield / von Mises); 0 = not known, no safety factor.
    #[serde(default)]
    pub yield_strength_mpa: f64,
    /// Ultimate tensile strength, MPa (`>= yield`); 0 = not known.
    #[serde(default)]
    pub ultimate_strength_mpa: f64,
}

/// `(name, density g/cm^3, E MPa, nu, yield MPa, ultimate MPa)` of the built-in library.
/// Typical room-temperature handbook values (metals in their common temper, plastics
/// unfilled / injection moulded).
const LIBRARY: [(&str, f64, f64, f64, f64, f64); 27] = [
    ("Aluminum 6061", 2.70, 68_900.0, 0.33, 276.0, 310.0),
    ("Aluminum 2024-T3", 2.78, 73_100.0, 0.33, 345.0, 483.0),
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
    // Printed, along the layers.
    ("Nylon PA6-CF", 1.09, 5_460.0, 0.38, 100.0, 102.0),
    ("TPU 95A", 1.21, 26.0, 0.45, 8.0, 39.0),
    // Small strains only: rubber is not linear.
    ("Rubber (NR 60A)", 1.10, 3.6, 0.49, 15.0, 20.0),
    ("Magnet NdFeB N42", 7.50, 160_000.0, 0.24, 80.0, 80.0),
    ("EPS Foam 20 kg/m³", 0.020, 5.0, 0.12, 0.10, 0.25),
    ("XPS Foam 35 kg/m³", 0.035, 15.0, 0.20, 0.30, 0.50),
    ("EPP Foam 30 kg/m³", 0.030, 3.0, 0.10, 0.15, 0.40),
    // Along the grain.
    ("Balsa", 0.16, 3_400.0, 0.23, 13.0, 20.0),
    ("Birch Plywood", 0.68, 9_000.0, 0.30, 40.0, 50.0),
    // Same strength in every direction of the sheet.
    ("Carbon Fiber Laminate", 1.55, 50_000.0, 0.30, 450.0, 450.0),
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

    /// Only what mass needs.
    pub fn with_density(name: &str, density_g_cm3: f64) -> Self {
        Self { name: name.into(), density_g_cm3, ..Self::default() }
    }

    /// Why a study cannot use it, `None` when it can.
    pub fn problem_in_study(&self) -> Option<String> {
        self.problem().or_else(|| {
            (self.youngs_modulus_mpa <= 0.0).then(|| format!("Material \"{}\" has no values for simulations: enter its Young's modulus and Poisson's ratio", self.name))
        })
    }

    /// `None` when valid, else why not.
    pub fn problem(&self) -> Option<String> {
        if self.name.trim().is_empty() {
            return Some("Material name must not be empty".into());
        }
        if !(self.density_g_cm3.is_finite() && self.density_g_cm3 > 0.0) {
            return Some(format!("Material \"{}\": density must be positive", self.name));
        }
        if !(self.youngs_modulus_mpa.is_finite() && self.youngs_modulus_mpa >= 0.0) {
            return Some(format!("Material \"{}\": Young's modulus must be positive, or 0 when it is not known", self.name));
        }
        if !(self.poisson_ratio.is_finite() && (0.0..0.5).contains(&self.poisson_ratio)) {
            return Some(format!("Material \"{}\": Poisson's ratio must be in [0, 0.5)", self.name));
        }
        if !(self.yield_strength_mpa.is_finite() && self.yield_strength_mpa >= 0.0) {
            return Some(format!("Material \"{}\": yield strength must be positive, or 0 when it is not known", self.name));
        }
        if !(self.ultimate_strength_mpa.is_finite() && (self.ultimate_strength_mpa == 0.0 || self.ultimate_strength_mpa >= self.yield_strength_mpa)) {
            return Some(format!("Material \"{}\": ultimate strength must not be below the yield strength", self.name));
        }
        None
    }
}

