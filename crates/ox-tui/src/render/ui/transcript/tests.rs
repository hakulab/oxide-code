use std::time::Instant;

use ox_protocol::tui::TranscriptViewMode;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::app::{ExpandOverrides, TrackedEntries, TranscriptEntry};
use crate::render::hit_map::HitMap;
use crate::render::transcript_cache::{
    RenderedCachedEntry, TranscriptCacheSync, TranscriptRenderCache, TranscriptStyleView,
};
use crate::style::config::{Density, TuiConfig};
use crate::style::theme::Theme;
use crate::test_support::buffer_text;

#[test]
fn transcript_render_cache_slices_past_u16_max_without_clamping() {
    let total = usize::from(u16::MAX) + 50;
    let entries = TrackedEntries::from_vec(vec![TranscriptEntry::System("synthetic".into())]);
    let theme = Theme::default();
    let config = TuiConfig::default();
    let style = TranscriptStyleView {
        width: 40,
        density: Density::Normal,
        prefixes: &config.chrome.prefixes,
        glyphs: &config.glyphs,
        theme: &theme,
        copy_buttons: false,
    };

    let mut cache = TranscriptRenderCache::new();
    let overrides = ExpandOverrides::new();
    cache.sync(
        TranscriptCacheSync {
            tracked: &entries,
            slice_start: 0,
            entry_offset: 0,
            hidden_turns: 0,
            transcript_view: TranscriptViewMode::Normal,
            expand_overrides: &overrides,
            surface_copied_block: None,
            highlight_user_turn: None,
            rewind_file_counts: &[],
            style,
            running_glyph: "*",
            now: Instant::now(),
        },
        |_, _, _, _, _| RenderedCachedEntry {
            lines: (0..total)
                .map(|idx| Line::raw(format!("transcript-row-{idx}")))
                .collect(),
            code_hits: Vec::new(),
            show_all_hit: None,
            toggleable: false,
        },
        Vec::new,
        |_, _| Vec::new(),
    );

    let start = total - 5;
    assert!(start > usize::from(u16::MAX));

    let mut terminal = Terminal::new(TestBackend::new(40, 5)).expect("test terminal");
    let mut hits = HitMap::default();
    let area = Rect::new(0, 0, 40, 5);

    terminal
        .draw(|frame| {
            let visible = cache.collect_viewport(start, 5, area, &mut hits);
            frame.render_widget(Paragraph::new(visible), area);
        })
        .expect("draw transcript tail");

    let rendered = buffer_text(terminal.backend().buffer());
    assert!(
        rendered.contains(&format!("transcript-row-{}", total - 1)),
        "tail row past u16::MAX must render cleanly:\n{rendered}"
    );
    assert!(
        rendered.contains(&format!("transcript-row-{start}")),
        "first visible row at start={start} must render cleanly:\n{rendered}"
    );
    assert!(
        !rendered.contains(&format!("transcript-row-{}", u16::MAX)),
        "output must not clamp to u16::MAX:\n{rendered}"
    );
}
