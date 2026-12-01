//! A monitor's work area changed without a display change (see `backend::work_area`).
use super::*;
use crate::backend::work_area::{plan, WorkAreaPlan, WorkAreaUpdate};
use crate::backend::MonitorInfo;

impl TilingEngine {
    /// Take the work areas of the live monitors (`live`, freshly read) and lay out again the
    /// monitors whose work area changed, and only those.  Bounds and scale stay as they are;
    /// a monitor that went or moved is reported for the full display-change path instead.
    /// The focus is not moved: a bar appearing is not a reason to activate a window.
    pub fn update_work_areas(
        &mut self,
        live: &[MonitorInfo],
        backend: &BackendHandle,
    ) -> WorkAreaUpdate {
        let known: Vec<_> = self
            .monitors
            .iter()
            .map(|(id, monitor)| (*id, monitor.bounds, monitor.work_area))
            .collect();
        let changes = match plan(&known, live) {
            WorkAreaPlan::DisplaySync => return WorkAreaUpdate::NeedsDisplaySync,
            WorkAreaPlan::Update(changes) if changes.is_empty() => {
                return WorkAreaUpdate::Unchanged
            }
            WorkAreaPlan::Update(changes) => changes,
        };
        for &(id, work_area) in &changes {
            let Some((bounds, scale)) = self
                .monitors
                .get(&id)
                .map(|monitor| (monitor.bounds, monitor.scale_factor))
            else {
                continue;
            };
            info!("Work area of monitor {} is now {:?}", id, work_area);
            self.sync_monitor_with_scale(id, bounds, work_area, scale);
        }
        let ids: Vec<OutputId> = changes.into_iter().map(|(id, _)| id).collect();
        for &id in &ids {
            self.apply_layout_for_monitor_with_activation(id, backend, false);
        }
        WorkAreaUpdate::Updated(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Column;
    use std::time::Duration;

    const SCREEN: Rect = Rect {
        loc: crate::utils::Point { x: 0, y: 0 },
        size: crate::utils::Size { w: 1200, h: 900 },
    };

    fn fixture() -> (TilingEngine, BackendHandle, OutputId, WindowId) {
        let mut cfg = LayoutConfig {
            outer_gaps: (0, 0, 0, 0),
            column_gap: 0,
            window_gap: 0,
            border_width: 0,
            reserve_top: 0,
            reserve_bottom: 0,
            reserve_left: 0,
            reserve_right: 0,
            column_width_mode: ColumnWidthMode::Proportional,
            ..LayoutConfig::default()
        };
        cfg.effects.border.off = true;
        cfg.effects.focus_ring.off = true;
        cfg.effects.tab_indicator.off = true;
        let mut engine = TilingEngine::new(cfg);
        let output = OutputId::from_name("work-area");
        engine.register_monitor(output, SCREEN, SCREEN);
        let backend = BackendHandle::default_for_test();
        let id = WindowId::new(-9501);
        let monitor = engine.monitors.get_mut(&output).unwrap();
        let mut column = Column::new();
        column.add_tile(crate::layout::Tile::new(id));
        monitor.workspace_mut().unwrap().columns.push(column);
        monitor.focus_column = Some(0);
        monitor.focus_window = Some(id);
        unthrottle(&mut engine);
        engine.apply_all(&backend);
        (engine, backend, output, id)
    }

    fn unthrottle(engine: &mut TilingEngine) {
        for (_, monitor) in engine.monitors.iter_mut() {
            for workspace in monitor.workspaces.values_mut() {
                for column in &mut workspace.columns {
                    for tile in &mut column.tiles {
                        tile.configure_throttle.min_interval = Duration::ZERO;
                    }
                }
            }
        }
    }

    fn live(work_area: Rect) -> MonitorInfo {
        MonitorInfo {
            id: OutputId::from_name("work-area"),
            name: "work-area".into(),
            bounds: SCREEN,
            work_area,
            is_primary: true,
            scale_factor: 1.0,
        }
    }

    #[test]
    fn a_bar_taking_the_top_of_the_monitor_moves_the_tiles_below_it() {
        let (mut engine, backend, output, id) = fixture();
        assert_eq!(engine.applied_state[&id].rect, SCREEN);

        let with_bar = Rect::new(0, 40, 1200, 860);
        assert_eq!(
            engine.update_work_areas(&[live(with_bar)], &backend),
            WorkAreaUpdate::Updated(vec![output])
        );
        assert_eq!(engine.monitors.get(&output).unwrap().work_area, with_bar);
        let rect = engine.applied_state[&id].rect;
        assert_eq!(rect, with_bar, "the one tile fills the new work area");

        // The same notification again changes nothing and lays nothing out.
        assert_eq!(
            engine.update_work_areas(&[live(with_bar)], &backend),
            WorkAreaUpdate::Unchanged
        );

        // The bar goes away: the tile takes the whole monitor back.
        unthrottle(&mut engine);
        assert_eq!(
            engine.update_work_areas(&[live(SCREEN)], &backend),
            WorkAreaUpdate::Updated(vec![output])
        );
        assert_eq!(engine.applied_state[&id].rect, SCREEN);
    }

    #[test]
    fn a_monitor_that_changed_its_bounds_is_left_to_the_display_change_path() {
        let (mut engine, backend, output, id) = fixture();
        let mut moved = live(SCREEN);
        moved.bounds = Rect::new(0, 0, 1920, 1080);
        moved.work_area = moved.bounds;
        assert_eq!(
            engine.update_work_areas(&[moved], &backend),
            WorkAreaUpdate::NeedsDisplaySync
        );
        assert_eq!(engine.monitors.get(&output).unwrap().work_area, SCREEN);
        assert_eq!(engine.applied_state[&id].rect, SCREEN);
    }
}
