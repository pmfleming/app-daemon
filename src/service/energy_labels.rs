//! Pure energy overview projection; state locking stays in the service.
use crate::{
    catalog::Catalog,
    history::EnergyTotal,
    metrics::{merged_labels, rate, rounded},
    model::{ApplicationEnergyOverview, ApplicationEnergySummary},
};
use shelllist_daemon_core::fixed_decimal;

pub(super) fn overview(
    mut totals: Vec<EnergyTotal>,
    catalog: &Catalog,
    since_ms: u64,
    until_ms: u64,
    limit: usize,
) -> ApplicationEnergyOverview {
    totals.sort_by(|left, right| {
        right
            .energy_mwh
            .total_cmp(&left.energy_mwh)
            .then(left.target_id.cmp(&right.target_id))
    });
    let total_energy_mwh = totals.iter().map(|value| value.energy_mwh).sum::<f64>();
    let energy_source = merged_labels(totals.iter().map(|value| value.energy_source.as_str()));
    let energy_confidence =
        merged_labels(totals.iter().map(|value| value.energy_confidence.as_str()));
    let applications = totals
        .into_iter()
        .take(limit.clamp(1, 100))
        .map(|value| {
            let identity = catalog.by_id(&value.target_id);
            ApplicationEnergySummary {
                energy_label: energy_label(value.energy_mwh),
                name: identity
                    .map(|entry| entry.name.clone())
                    .unwrap_or_else(|| value.target_id.clone()),
                icon: identity.map(|entry| entry.icon.clone()).unwrap_or_default(),
                share: rate(value.energy_mwh, total_energy_mwh, 4),
                target_id: value.target_id,
                energy_mwh: value.energy_mwh,
            }
        })
        .collect();
    ApplicationEnergyOverview {
        total_energy_label: energy_label(total_energy_mwh),
        since_ms,
        until_ms,
        total_energy_mwh: rounded(total_energy_mwh, 4),
        energy_source,
        energy_confidence,
        applications,
    }
}

fn energy_label(mwh: f64) -> String {
    if !mwh.is_finite() || mwh < 0.0 {
        return "Unavailable".into();
    }
    let (value, decimals, unit) = if mwh >= 1000.0 {
        (mwh / 1000.0, 2, "Wh")
    } else {
        (mwh, u8::from(mwh < 100.0), "mWh")
    };
    fixed_decimal(value, decimals)
        .map_or_else(|| "Unavailable".into(), |value| format!("{value} {unit}"))
}
#[cfg(test)]
mod tests {
    use super::{energy_label, overview};
    use crate::history::EnergyTotal;

    #[test]
    fn overview_ranks_by_energy_then_id_and_falls_back_to_the_target_id() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("known.desktop"),
            "[Desktop Entry]\nType=Application\nName=Known\nIcon=known\nExec=known\n",
        )?;
        let catalog = crate::catalog::Catalog::from_paths(vec![directory.path().into()]);
        let total = |id: &str, energy_mwh, confidence: &str| EnergyTotal {
            target_id: id.into(),
            energy_mwh,
            energy_source: "rapl".into(),
            energy_confidence: confidence.into(),
        };
        let totals = vec![
            total("zed.desktop", 300.0, "estimated"),
            total("known.desktop", 900.0, "measured"),
            total("other.desktop", 300.0, "measured"),
        ];
        let result = overview(totals, &catalog, 1, 2, 2);
        let ranked: Vec<_> = result
            .applications
            .iter()
            .map(|app| {
                (
                    app.target_id.as_str(),
                    app.name.as_str(),
                    app.icon.as_str(),
                    app.share,
                )
            })
            .collect();
        assert_eq!(
            ranked,
            [
                ("known.desktop", "Known", "known", 0.6),
                ("other.desktop", "other.desktop", "", 0.2)
            ]
        );
        assert_eq!(
            (
                result.total_energy_label.as_str(),
                result.energy_source.as_str(),
                result.energy_confidence.as_str()
            ),
            ("1.50 Wh", "rapl", "mixed")
        );
        assert_eq!(
            overview(Vec::new(), &catalog, 1, 2, 0).energy_source,
            "unavailable"
        );
        Ok(())
    }

    #[test]
    fn units_change_only_at_one_wh_and_unknown_is_not_zero() {
        for (value, expected) in [
            (0.0, "0.0 mWh"),
            (12.34, "12.3 mWh"),
            (99.99, "100.0 mWh"),
            (100.0, "100 mWh"),
            (999.0, "999 mWh"),
            (1000.0, "1.00 Wh"),
            (1250.0, "1.25 Wh"),
            (f64::NAN, "Unavailable"),
            (f64::INFINITY, "Unavailable"),
            (f64::NEG_INFINITY, "Unavailable"),
            (-1.0, "Unavailable"),
        ] {
            assert_eq!(energy_label(value), expected, "{value}");
        }
    }
}
