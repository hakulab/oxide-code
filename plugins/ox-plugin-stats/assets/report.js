// cspell:words labelledby
(function () {
  'use strict';

  const SVG_NS = 'http://www.w3.org/2000/svg';

  function el(tag, attrs, text) {
    const node = document.createElement(tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v !== null && v !== undefined) {
          node.setAttribute(k, String(v));
        }
      }
    }
    if (text !== undefined && text !== null) {
      node.textContent = String(text);
    }
    return node;
  }

  function svgEl(tag, attrs, text) {
    const node = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v !== null && v !== undefined) {
          node.setAttribute(k, String(v));
        }
      }
    }
    if (text !== undefined && text !== null) {
      node.textContent = String(text);
    }
    return node;
  }

  function fmtTokens(n) {
    if (n === null || n === undefined) return '--';
    if (n >= 1e9) return (n / 1e9).toFixed(2) + 'B';
    if (n >= 1e6) return (n / 1e6).toFixed(2) + 'M';
    if (n >= 1e3) return (n / 1e3).toFixed(1) + 'K';
    return String(n);
  }

  function fmtInt(n) {
    if (n === null || n === undefined) return '--';
    return Number(n).toLocaleString('en-US');
  }

  function fmtCost(micros) {
    if (micros === null || micros === undefined) return '--';
    const dollars = micros / 1_000_000;
    const sign = dollars < 0 ? '-' : '';
    return sign + '$' + Math.abs(dollars).toFixed(4);
  }

  function fmtPct(v) {
    if (v === null || v === undefined) return '--';
    return Number(v).toFixed(1) + '%';
  }

  function fmtDuration(ms) {
    if (ms === null || ms === undefined) return '--';
    if (ms >= 60_000) {
      const totalSecs = Math.round(ms / 1000);
      const mins = Math.floor(totalSecs / 60);
      const secs = totalSecs - mins * 60;
      return mins + 'm ' + secs + 's';
    }
    if (ms >= 1000) return (ms / 1000).toFixed(2) + 's';
    return Math.round(ms) + 'ms';
  }

  function fmtBytes(b) {
    if (b === null || b === undefined) return '--';
    if (b >= 1_048_576) return (b / 1_048_576).toFixed(1) + ' MB';
    if (b >= 1024) return (b / 1024).toFixed(1) + ' KB';
    return Math.round(b) + ' B';
  }

  function fmtTps(tps) {
    if (tps === null || tps === undefined) return '--';
    return Number(tps).toFixed(1) + ' tok/s';
  }

  function renderHeader(root, data) {
    const header = el('header', { class: 'report-header' });
    header.appendChild(el('h1', { class: 'report-title' }, 'oxide-code usage analytics'));
    const meta = el('div', { class: 'report-meta' });
    meta.appendChild(el('span', { class: 'range-badge' }, data.range_label));
    meta.appendChild(el('span', null, 'Generated ' + data.generated_at));
    header.appendChild(meta);
    root.appendChild(header);
  }

  function renderKpis(root, summary) {
    const sec = el('section', { 'class': 'report-section', 'aria-labelledby': 'kpi-heading' });
    sec.appendChild(el('h2', { id: 'kpi-heading', class: 'section-heading' }, 'Overview'));
    const grid = el('div', { class: 'kpi-grid' });

    const errorSub =
      summary.turns > 0
        ? fmtInt(summary.error_turns) + ' failed turns (' + fmtPct(summary.error_rate_pct) + ')'
        : 'No turns recorded';

    const cards = [
      {
        label: 'Sessions',
        value: fmtInt(summary.sessions),
        sub: fmtInt(summary.turns) + ' turns recorded',
      },
      {
        label: 'Total tokens',
        value: fmtTokens(summary.total_tokens),
        sub: fmtTokens(summary.input_tokens) + ' in / ' + fmtTokens(summary.output_tokens) + ' out',
      },
      {
        label: 'Est. cost',
        value: fmtCost(summary.cost_micros),
        sub: summary.cost_micros === null ? 'Unpriced turns' : 'Recorded provider spend',
      },
      {
        label: 'Cache hit rate',
        value: fmtPct(summary.cache_hit_pct),
        sub:
          fmtTokens(summary.cache_read_tokens) +
          ' read / ' +
          fmtTokens(summary.cache_write_tokens) +
          ' write',
      },
      {
        label: 'Avg turn latency',
        value: fmtDuration(summary.avg_duration_ms),
        sub: 'TTFT ' + fmtDuration(summary.avg_ttft_ms) + ' | ' + fmtTps(summary.output_tps),
      },
      {
        label: 'Reliability',
        value: summary.turns > 0 ? fmtPct(100 - (summary.error_rate_pct || 0)) : '--',
        sub: errorSub,
      },
    ];

    for (const c of cards) {
      const card = el('div', { class: 'kpi-card' });
      card.appendChild(el('div', { class: 'kpi-label' }, c.label));
      card.appendChild(el('div', { class: 'kpi-value' }, c.value));
      card.appendChild(el('div', { class: 'kpi-sub' }, c.sub));
      grid.appendChild(card);
    }

    sec.appendChild(grid);
    root.appendChild(sec);
  }

  function renderHighlights(root, highlights) {
    if (!highlights || highlights.length === 0) return;
    const sec = el('section', {
      'class': 'report-section',
      'aria-labelledby': 'highlights-heading',
    });
    sec.appendChild(
      el('h2', { id: 'highlights-heading', class: 'section-heading' }, 'Highlights and friction'),
    );
    const list = el('div', { class: 'highlights-grid' });

    const badgeMap = {
      info: { icon: 'i', label: 'Info', cls: 'highlight-info' },
      warn: { icon: '!', label: 'Warning', cls: 'highlight-warn' },
      danger: { icon: 'x', label: 'Alert', cls: 'highlight-danger' },
    };

    for (const item of highlights) {
      const meta = badgeMap[item.severity] || badgeMap.info;
      const card = el('article', { class: 'highlight-card ' + meta.cls });
      const head = el('div', { class: 'highlight-head' });
      head.appendChild(
        el('span', { 'class': 'highlight-glyph', 'aria-hidden': 'true' }, meta.icon),
      );
      head.appendChild(el('span', null, meta.label + ' - ' + item.category));
      card.appendChild(head);
      card.appendChild(el('div', { class: 'highlight-title' }, item.title));
      card.appendChild(el('p', { class: 'highlight-detail' }, item.detail));
      list.appendChild(card);
    }

    sec.appendChild(list);
    root.appendChild(sec);
  }

  function renderHeatmap(root, heatmap, summary) {
    const sec = el('section', { 'class': 'report-section', 'aria-labelledby': 'heatmap-heading' });
    sec.appendChild(
      el(
        'h2',
        { id: 'heatmap-heading', class: 'section-heading' },
        'Activity heatmap (last 24 weeks)',
      ),
    );
    const card = el('div', { class: 'surface-card' });

    if (!heatmap || heatmap.length === 0) {
      card.appendChild(
        el(
          'div',
          { class: 'chart-empty' },
          'No daily activity recorded yet. Run sessions in oxide-code to populate the 24-week heatmap.',
        ),
      );
      sec.appendChild(card);
      root.appendChild(sec);
      return;
    }

    const activeDays = heatmap.filter((d) => d.value > 0).length;
    const header = el('div', { class: 'heatmap-header' });
    const stats = el('div', { class: 'heatmap-stats' });
    stats.appendChild(el('span', null, 'Active days: ' + fmtInt(activeDays)));
    stats.appendChild(
      el('span', null, 'Current streak: ' + fmtInt(summary.current_streak_days) + 'd'),
    );
    stats.appendChild(
      el('span', null, 'Longest streak: ' + fmtInt(summary.longest_streak_days) + 'd'),
    );
    if (summary.peak_day_date) {
      stats.appendChild(
        el(
          'span',
          null,
          'Peak day: ' + summary.peak_day_date + ' (' + fmtTokens(summary.peak_day_tokens) + ')',
        ),
      );
    }

    const legend = el('div', {
      'class': 'heatmap-legend',
      'aria-label': 'Activity intensity scale',
    });
    legend.appendChild(el('span', null, 'Less'));
    for (let lvl = 0; lvl <= 4; lvl++) {
      legend.appendChild(
        el('span', {
          'class': 'legend-swatch',
          'style': 'background: var(--heat-' + lvl + ')',
          'aria-hidden': 'true',
        }),
      );
    }
    legend.appendChild(el('span', null, 'More'));

    header.appendChild(stats);
    header.appendChild(legend);
    card.appendChild(header);

    const scroll = el('div', { class: 'heatmap-scroll' });
    const grid = el('div', {
      'class': 'heatmap-grid',
      'role': 'group',
      'aria-label': 'Daily token activity grid, use arrow keys to navigate days',
    });

    const detail = el(
      'div',
      { 'class': 'heatmap-detail', 'aria-live': 'polite' },
      'Select or focus a day cell to inspect its token volume.',
    );

    const cells = [];
    let selectedIndex = heatmap.length - 1;

    function updateDetail(idx, press) {
      const day = heatmap[idx];
      if (!day) return;
      detail.textContent =
        day.date +
        ': ' +
        fmtInt(day.value) +
        ' tokens (' +
        fmtTokens(day.value) +
        '), intensity ' +
        day.level +
        '/4';
      if (press) {
        for (let i = 0; i < cells.length; i++) {
          cells[i].setAttribute('aria-pressed', i === idx ? 'true' : 'false');
          cells[i].setAttribute('tabindex', i === idx ? '0' : '-1');
        }
        selectedIndex = idx;
      }
    }

    for (let i = 0; i < heatmap.length; i++) {
      const day = heatmap[i];
      const btn = el('button', {
        'type': 'button',
        'class': 'heat-cell',
        'data-level': day.level,
        'tabindex': i === selectedIndex ? '0' : '-1',
        'aria-pressed': 'false',
        'aria-label': day.date + ', ' + fmtInt(day.value) + ' tokens',
      });

      btn.addEventListener('mouseenter', () => updateDetail(i, false));
      btn.addEventListener('focus', () => updateDetail(i, false));
      btn.addEventListener('click', () => updateDetail(i, true));
      btn.addEventListener('keydown', (ev) => {
        let next = null;
        if (ev.key === 'ArrowDown') next = Math.min(heatmap.length - 1, i + 1);
        else if (ev.key === 'ArrowUp') next = Math.max(0, i - 1);
        else if (ev.key === 'ArrowRight') next = Math.min(heatmap.length - 1, i + 7);
        else if (ev.key === 'ArrowLeft') next = Math.max(0, i - 7);
        else if (ev.key === 'Home') next = 0;
        else if (ev.key === 'End') next = heatmap.length - 1;
        if (next !== null) {
          ev.preventDefault();
          for (let j = 0; j < cells.length; j++) {
            cells[j].setAttribute('tabindex', j === next ? '0' : '-1');
          }
          cells[next].focus();
        }
      });

      cells.push(btn);
      grid.appendChild(btn);
    }

    scroll.appendChild(grid);
    card.appendChild(scroll);
    card.appendChild(detail);
    sec.appendChild(card);
    root.appendChild(sec);

    scroll.scrollLeft = scroll.scrollWidth;
    if (typeof requestAnimationFrame === 'function') {
      requestAnimationFrame(() => {
        scroll.scrollLeft = scroll.scrollWidth;
      });
    }
  }

  function buildDataDisclosure(captionText, headers, rows) {
    const details = el('details', { class: 'data-disclosure' });
    details.appendChild(el('summary', null, 'View data table'));
    const wrap = el('div', { class: 'table-scroll mt-2', tabindex: '0' });
    const table = el('table', { class: 'data-table' });
    table.appendChild(el('caption', { class: 'sr-only' }, captionText));

    const thead = el('thead');
    const headRow = el('tr');
    for (const h of headers) {
      headRow.appendChild(el('th', { scope: 'col', class: h.num ? 'num' : null }, h.label));
    }
    thead.appendChild(headRow);
    table.appendChild(thead);

    const tbody = el('tbody');
    for (const r of rows) {
      const tr = el('tr');
      for (let i = 0; i < headers.length; i++) {
        tr.appendChild(el('td', { class: headers[i].num ? 'num' : null }, r[i]));
      }
      tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    wrap.appendChild(table);
    details.appendChild(wrap);
    return details;
  }

  function renderTokensChart(trends) {
    const card = el('div', { class: 'chart-card' });
    card.appendChild(el('h3', { class: 'chart-title' }, 'Daily token volume'));

    if (!trends || trends.length === 0) {
      card.appendChild(
        el('div', { class: 'chart-empty' }, 'No daily token activity recorded in this timeframe.'),
      );
      return card;
    }

    const peak = trends.reduce((a, b) => (b.total_tokens >= a.total_tokens ? b : a), trends[0]);
    card.appendChild(
      el(
        'p',
        { class: 'chart-takeaway' },
        'Peak day ' +
          peak.date +
          ' reached ' +
          fmtTokens(peak.total_tokens) +
          ' tokens (axis starts at 0).',
      ),
    );

    const series = [
      { key: 'input_tokens', label: 'Input', color: 'var(--series-input)' },
      { key: 'output_tokens', label: 'Output', color: 'var(--series-output)' },
      { key: 'cache_read_tokens', label: 'Cache read', color: 'var(--series-cache-read)' },
      { key: 'cache_write_tokens', label: 'Cache write', color: 'var(--series-cache-write)' },
    ];
    const legend = el('div', { class: 'chart-legend' });
    for (const s of series) {
      const item = el('span', { class: 'chart-legend-item' });
      item.appendChild(
        el('span', {
          'class': 'legend-swatch',
          'style': 'background:' + s.color,
          'aria-hidden': 'true',
        }),
      );
      item.appendChild(el('span', null, s.label));
      legend.appendChild(item);
    }
    card.appendChild(legend);

    const W = 380;
    const H = 176;
    const padL = 48;
    const padR = 12;
    const padT = 16;
    const padB = 26;
    const plotW = W - padL - padR;
    const plotH = H - padT - padB;
    const maxVal = Math.max(1, ...trends.map((d) => d.total_tokens));

    const svg = svgEl('svg', {
      'class': 'chart-svg',
      'viewBox': '0 0 ' + W + ' ' + H,
      'role': 'img',
      'aria-labelledby': 'tokens-chart-title tokens-chart-desc',
    });
    svg.appendChild(
      svgEl('title', { id: 'tokens-chart-title' }, 'Daily token volume stacked bar chart'),
    );
    svg.appendChild(
      svgEl(
        'desc',
        { id: 'tokens-chart-desc' },
        'Proportional stacked bars from zero across ' +
          trends.length +
          ' days. Peak was ' +
          fmtTokens(peak.total_tokens) +
          ' on ' +
          peak.date +
          '.',
      ),
    );

    svg.appendChild(
      svgEl('line', {
        x1: padL,
        y1: padT + plotH,
        x2: W - padR,
        y2: padT + plotH,
        stroke: 'var(--border-strong)',
      }),
    );
    svg.appendChild(
      svgEl(
        'text',
        {
          'x': padL - 6,
          'y': padT + 4,
          'text-anchor': 'end',
          'font-size': '10',
          'fill': 'var(--ink-secondary)',
        },
        fmtTokens(maxVal),
      ),
    );
    svg.appendChild(
      svgEl(
        'text',
        {
          'x': padL - 6,
          'y': padT + plotH + 3,
          'text-anchor': 'end',
          'font-size': '10',
          'fill': 'var(--ink-secondary)',
        },
        '0',
      ),
    );

    const slotW = plotW / trends.length;
    const barW = Math.min(slotW, Math.max(1, Math.min(26, slotW * 0.72)));

    for (let i = 0; i < trends.length; i++) {
      const d = trends[i];
      const x = padL + i * slotW + (slotW - barW) / 2;
      let yCursor = padT + plotH;
      for (const s of series) {
        const val = d[s.key] || 0;
        if (val <= 0) continue;
        const h = (val / maxVal) * plotH;
        yCursor -= h;
        const rect = svgEl('rect', {
          x: x.toFixed(1),
          y: yCursor.toFixed(1),
          width: barW.toFixed(1),
          height: Math.max(0.5, h).toFixed(1),
          fill: s.color,
        });
        rect.appendChild(svgEl('title', null, d.date + ' ' + s.label + ': ' + fmtInt(val)));
        svg.appendChild(rect);
      }
      if (i === 0 || i === trends.length - 1 || i === Math.floor(trends.length / 2)) {
        svg.appendChild(
          svgEl(
            'text',
            {
              'x': (x + barW / 2).toFixed(1),
              'y': H - 8,
              'text-anchor': 'middle',
              'font-size': '10',
              'fill': 'var(--ink-secondary)',
            },
            d.date.slice(5),
          ),
        );
      }
    }

    card.appendChild(svg);
    card.appendChild(
      buildDataDisclosure(
        'Daily token counts by bucket (tokens)',
        [
          { label: 'Date', num: false },
          { label: 'Input', num: true },
          { label: 'Output', num: true },
          { label: 'Cache read', num: true },
          { label: 'Cache write', num: true },
          { label: 'Total', num: true },
        ],
        trends.map((d) => [
          d.date,
          fmtInt(d.input_tokens),
          fmtInt(d.output_tokens),
          fmtInt(d.cache_read_tokens),
          fmtInt(d.cache_write_tokens),
          fmtInt(d.total_tokens),
        ]),
      ),
    );
    return card;
  }

  function renderLineChart(config) {
    const card = el('div', { class: 'chart-card' });
    card.appendChild(el('h3', { class: 'chart-title' }, config.title));

    const valid = config.points.filter((p) => p.value !== null && p.value !== undefined);
    if (valid.length === 0) {
      card.appendChild(el('div', { class: 'chart-empty' }, config.emptyText));
      return card;
    }

    const latest = valid[valid.length - 1];
    card.appendChild(
      el(
        'p',
        { class: 'chart-takeaway' },
        'Latest (' +
          latest.date +
          '): ' +
          config.formatValue(latest.value) +
          ' across ' +
          valid.length +
          ' days.',
      ),
    );

    const W = 380;
    const H = 184;
    const padL = 56;
    const padR = 16;
    const padT = 24;
    const padB = 26;
    const plotW = W - padL - padR;
    const plotH = H - padT - padB;
    const maxVal =
      config.fixedMax !== undefined
        ? config.fixedMax
        : Math.max(0.0001, ...valid.map((p) => p.value));

    const svg = svgEl('svg', {
      'class': 'chart-svg',
      'viewBox': '0 0 ' + W + ' ' + H,
      'role': 'img',
      'aria-labelledby': config.id + '-title ' + config.id + '-desc',
    });
    svg.appendChild(svgEl('title', { id: config.id + '-title' }, config.title));
    svg.appendChild(svgEl('desc', { id: config.id + '-desc' }, config.desc));

    svg.appendChild(
      svgEl('line', {
        x1: padL,
        y1: padT + plotH,
        x2: W - padR,
        y2: padT + plotH,
        stroke: 'var(--border-strong)',
      }),
    );
    svg.appendChild(
      svgEl(
        'text',
        {
          'x': padL - 6,
          'y': padT + 4,
          'text-anchor': 'end',
          'font-size': '10',
          'fill': 'var(--ink-secondary)',
        },
        config.formatAxis(maxVal),
      ),
    );
    svg.appendChild(
      svgEl(
        'text',
        {
          'x': padL - 6,
          'y': padT + plotH + 3,
          'text-anchor': 'end',
          'font-size': '10',
          'fill': 'var(--ink-secondary)',
        },
        config.formatAxis(0),
      ),
    );

    const coords = valid.map((p, idx) => {
      const x = valid.length === 1 ? padL + plotW / 2 : padL + (plotW * idx) / (valid.length - 1);
      const y = padT + plotH - (Math.min(maxVal, Math.max(0, p.value)) / maxVal) * plotH;
      return { x, y, date: p.date, value: p.value };
    });

    if (coords.length > 1) {
      const linePath = coords
        .map((c, idx) => (idx === 0 ? 'M ' : 'L ') + c.x.toFixed(1) + ' ' + c.y.toFixed(1))
        .join(' ');
      svg.appendChild(
        svgEl('path', {
          'd': linePath,
          'fill': 'none',
          'stroke': config.color,
          'stroke-width': '2.2',
        }),
      );
    }

    for (let i = 0; i < coords.length; i++) {
      const c = coords[i];
      const dot = svgEl('circle', {
        cx: c.x.toFixed(1),
        cy: c.y.toFixed(1),
        r: coords.length > 24 ? '2.5' : '3.5',
        fill: config.color,
      });
      dot.appendChild(svgEl('title', null, c.date + ': ' + config.formatValue(c.value)));
      svg.appendChild(dot);

      if (i === 0 || i === coords.length - 1 || i === Math.floor(coords.length / 2)) {
        const anchor =
          coords.length > 1 && i === 0
            ? 'start'
            : coords.length > 1 && i === coords.length - 1
              ? 'end'
              : 'middle';
        svg.appendChild(
          svgEl(
            'text',
            {
              'x': c.x.toFixed(1),
              'y': H - 8,
              'text-anchor': anchor,
              'font-size': '10',
              'fill': 'var(--ink-secondary)',
            },
            c.date.slice(5),
          ),
        );
      }
    }

    // Direct end-point pill positioned cleanly off the polyline.
    const lastCoord = coords[coords.length - 1];
    const labelText = config.formatValue(lastCoord.value);
    const pillW = Math.max(36, labelText.length * 6.5 + 10);
    const pillH = 16;
    const placeBelow = lastCoord.y < padT + 20;
    const pillY = placeBelow
      ? Math.min(padT + plotH - pillH - 2, lastCoord.y + 8)
      : Math.max(2, lastCoord.y - pillH - 6);
    const pillX = Math.max(padL, Math.min(W - padR - pillW, lastCoord.x - pillW + 4));

    svg.appendChild(
      svgEl('rect', {
        'x': pillX.toFixed(1),
        'y': pillY.toFixed(1),
        'width': pillW.toFixed(1),
        'height': pillH,
        'rx': '3',
        'fill': 'var(--surface-card)',
        'stroke': 'var(--border-subtle)',
        'stroke-width': '1',
      }),
    );
    svg.appendChild(
      svgEl(
        'text',
        {
          'x': (pillX + pillW / 2).toFixed(1),
          'y': (pillY + 11.5).toFixed(1),
          'text-anchor': 'middle',
          'font-size': '10',
          'font-weight': '600',
          'fill': 'var(--ink-primary)',
        },
        labelText,
      ),
    );

    card.appendChild(svg);
    card.appendChild(
      buildDataDisclosure(
        config.captionText,
        [
          { label: 'Date', num: false },
          { label: config.valueLabel, num: true },
        ],
        valid.map((p) => [p.date, config.formatValue(p.value)]),
      ),
    );
    return card;
  }

  function renderTrends(root, trends) {
    const sec = el('section', { 'class': 'report-section', 'aria-labelledby': 'trends-heading' });
    sec.appendChild(el('h2', { id: 'trends-heading', class: 'section-heading' }, 'Daily trends'));
    const grid = el('div', { class: 'charts-grid' });

    grid.appendChild(renderTokensChart(trends));

    grid.appendChild(
      renderLineChart({
        id: 'cost-chart',
        title: 'Daily estimated cost',
        desc: 'Line chart of estimated daily provider cost in USD.',
        captionText: 'Daily estimated spend in USD',
        emptyText: 'No priced usage events recorded in this timeframe.',
        color: 'var(--series-cost)',
        valueLabel: 'Est. cost (USD)',
        points: (trends || []).map((d) => ({
          date: d.date,
          value: d.cost_micros === null ? null : d.cost_micros / 1_000_000,
        })),
        formatAxis: (v) => (v === 0 ? '$0' : v < 0.01 ? '$' + v.toFixed(4) : '$' + v.toFixed(2)),
        formatValue: (v) => '$' + v.toFixed(4),
      }),
    );

    grid.appendChild(
      renderLineChart({
        id: 'cache-chart',
        title: 'Daily cache hit rate',
        desc: 'Line chart of daily prompt cache hit percentage from 0% to 100%.',
        captionText: 'Daily prompt cache hit ratio (%)',
        emptyText: 'No prompt cache samples recorded in this timeframe.',
        color: 'var(--series-cache-pct)',
        fixedMax: 100,
        valueLabel: 'Cache hit (%)',
        points: (trends || []).map((d) => ({
          date: d.date,
          value: d.cache_hit_pct,
        })),
        formatAxis: (v) => Math.round(v) + '%',
        formatValue: (v) => fmtPct(v),
      }),
    );

    sec.appendChild(grid);
    root.appendChild(sec);
  }

  function renderSortableTable(root, config) {
    const sec = el('section', {
      'class': 'report-section',
      'aria-labelledby': config.id + '-heading',
    });
    sec.appendChild(
      el('h2', { id: config.id + '-heading', class: 'section-heading' }, config.title),
    );

    if (!config.rows || config.rows.length === 0) {
      sec.appendChild(el('div', { class: 'empty-state' }, config.emptyText));
      root.appendChild(sec);
      return;
    }

    sec.appendChild(el('p', { class: 'table-hint' }, config.caption));

    let sortKey = config.defaultSortKey;
    let sortDir = config.defaultSortDir || 'desc';

    const wrap = el('div', {
      'class': 'table-scroll',
      'tabindex': '0',
      'role': 'region',
      'aria-labelledby': config.id + '-heading',
    });
    const table = el('table', { class: 'data-table' });
    table.appendChild(el('caption', { class: 'sr-only' }, config.title + '. ' + config.caption));
    const thead = el('thead');
    const headRow = el('tr');
    const tbody = el('tbody');
    const tfoot = el('tfoot');
    const thMap = new Map();

    function compareRows(a, b) {
      const col = config.columns.find((c) => c.key === sortKey);
      const av = a[sortKey];
      const bv = b[sortKey];
      const aNull = av === null || av === undefined;
      const bNull = bv === null || bv === undefined;
      if (aNull && bNull) return 0;
      if (aNull) return 1;
      if (bNull) return -1;
      const cmp =
        col && col.type === 'string'
          ? String(av).localeCompare(String(bv))
          : Number(av) - Number(bv);
      return sortDir === 'asc' ? cmp : -cmp;
    }

    function renderBody() {
      const sorted = config.rows.slice().sort(compareRows);
      while (tbody.firstChild) {
        tbody.removeChild(tbody.firstChild);
      }
      for (const row of sorted) {
        const tr = el('tr');
        for (let i = 0; i < config.columns.length; i++) {
          const col = config.columns[i];
          const classes = [];
          if (col.num) classes.push('num');
          if (col.mono) classes.push('font-mono');
          const cellTag = i === 0 ? 'th' : 'td';
          const attrs = { class: classes.length ? classes.join(' ') : null };
          if (i === 0) attrs.scope = 'row';
          tr.appendChild(el(cellTag, attrs, col.format(row[col.key], row)));
        }
        tbody.appendChild(tr);
      }
      for (const [key, entry] of thMap.entries()) {
        if (key === sortKey) {
          entry.th.setAttribute('aria-sort', sortDir === 'asc' ? 'ascending' : 'descending');
          entry.ind.textContent = sortDir === 'asc' ? '^' : 'v';
        } else {
          entry.th.setAttribute('aria-sort', 'none');
          entry.ind.textContent = '';
        }
      }
    }

    for (const col of config.columns) {
      const th = el('th', { 'scope': 'col', 'class': col.num ? 'num' : null, 'aria-sort': 'none' });
      const btn = el('button', { type: 'button', class: 'sort-btn' });
      btn.appendChild(el('span', null, col.label));
      const ind = el('span', { 'class': 'sort-indicator', 'aria-hidden': 'true' });
      btn.appendChild(ind);
      btn.addEventListener('click', () => {
        if (sortKey === col.key) {
          sortDir = sortDir === 'asc' ? 'desc' : 'asc';
        } else {
          sortKey = col.key;
          sortDir = col.type === 'string' ? 'asc' : 'desc';
        }
        renderBody();
      });
      th.appendChild(btn);
      headRow.appendChild(th);
      thMap.set(col.key, { th, ind });
    }

    thead.appendChild(headRow);
    table.appendChild(thead);
    table.appendChild(tbody);

    if (config.footerCells) {
      const footRow = el('tr');
      for (let i = 0; i < config.columns.length; i++) {
        const cellTag = i === 0 ? 'th' : 'td';
        const attrs = { class: config.columns[i].num ? 'num' : null };
        if (i === 0) attrs.scope = 'row';
        footRow.appendChild(el(cellTag, attrs, config.footerCells[i]));
      }
      tfoot.appendChild(footRow);
      table.appendChild(tfoot);
    }

    renderBody();
    wrap.appendChild(table);
    sec.appendChild(wrap);
    root.appendChild(sec);
  }

  function renderModelsTable(root, models, summary) {
    renderSortableTable(root, {
      id: 'models-table',
      title: 'Model breakdown',
      caption: 'Click any column header to sort models. Totals stay pinned in the footer.',
      emptyText:
        'No model usage recorded for this period. Run a session in oxide-code to collect metrics.',
      rows: models,
      defaultSortKey: 'total_tokens',
      defaultSortDir: 'desc',
      columns: [
        { key: 'model', label: 'Model', type: 'string', num: false, mono: true, format: (v) => v },
        { key: 'turns', label: 'Turns', type: 'number', num: true, format: fmtInt },
        { key: 'error_turns', label: 'Errors', type: 'number', num: true, format: fmtInt },
        { key: 'share_pct', label: 'Share (%)', type: 'number', num: true, format: fmtPct },
        {
          key: 'total_tokens',
          label: 'Total tokens',
          type: 'number',
          num: true,
          format: fmtTokens,
        },
        { key: 'cache_hit_pct', label: 'Cache hit (%)', type: 'number', num: true, format: fmtPct },
        {
          key: 'avg_duration_ms',
          label: 'Avg latency',
          type: 'number',
          num: true,
          format: fmtDuration,
        },
        { key: 'avg_ttft_ms', label: 'Avg TTFT', type: 'number', num: true, format: fmtDuration },
        { key: 'output_tps', label: 'Output TPS', type: 'number', num: true, format: fmtTps },
        {
          key: 'cost_micros',
          label: 'Est. cost (USD)',
          type: 'number',
          num: true,
          format: fmtCost,
        },
      ],
      footerCells: [
        'Total',
        fmtInt(summary.turns),
        fmtInt(summary.error_turns),
        '100.0%',
        fmtTokens(summary.total_tokens),
        fmtPct(summary.cache_hit_pct),
        fmtDuration(summary.avg_duration_ms),
        fmtDuration(summary.avg_ttft_ms),
        fmtTps(summary.output_tps),
        fmtCost(summary.cost_micros),
      ],
    });
  }

  function renderToolsTable(root, tools, summary) {
    let durSum = 0;
    let durSamples = 0;
    let maxDur = null;
    let bytesSum = 0;
    let bytesSamples = 0;

    for (const t of tools || []) {
      if (t.avg_duration_ms !== null && t.duration_samples > 0) {
        durSum += t.avg_duration_ms * t.duration_samples;
        durSamples += t.duration_samples;
      }
      if (t.max_duration_ms !== null && (maxDur === null || t.max_duration_ms > maxDur)) {
        maxDur = t.max_duration_ms;
      }
      if (t.avg_output_bytes !== null && t.output_bytes_samples > 0) {
        bytesSum += t.avg_output_bytes * t.output_bytes_samples;
        bytesSamples += t.output_bytes_samples;
      }
    }

    const totalErrPct =
      summary.total_tool_calls > 0
        ? (summary.total_tool_errors / summary.total_tool_calls) * 100
        : null;

    renderSortableTable(root, {
      id: 'tools-table',
      title: 'Tool execution breakdown',
      caption: 'Click any column header to sort tools. Weighted averages appear in the footer.',
      emptyText:
        'No tool calls recorded for this period. Tool metrics appear after PostToolUse events.',
      rows: tools,
      defaultSortKey: 'calls',
      defaultSortDir: 'desc',
      columns: [
        {
          key: 'tool_name',
          label: 'Tool',
          type: 'string',
          num: false,
          mono: true,
          format: (v) => v,
        },
        { key: 'calls', label: 'Calls', type: 'number', num: true, format: fmtInt },
        { key: 'share_pct', label: 'Share (%)', type: 'number', num: true, format: fmtPct },
        { key: 'error_count', label: 'Errors', type: 'number', num: true, format: fmtInt },
        { key: 'error_pct', label: 'Error rate (%)', type: 'number', num: true, format: fmtPct },
        {
          key: 'avg_duration_ms',
          label: 'Avg duration',
          type: 'number',
          num: true,
          format: fmtDuration,
        },
        {
          key: 'max_duration_ms',
          label: 'Max duration',
          type: 'number',
          num: true,
          format: fmtDuration,
        },
        {
          key: 'avg_output_bytes',
          label: 'Avg output',
          type: 'number',
          num: true,
          format: fmtBytes,
        },
      ],
      footerCells: [
        'Total',
        fmtInt(summary.total_tool_calls),
        '100.0%',
        fmtInt(summary.total_tool_errors),
        fmtPct(totalErrPct),
        durSamples > 0 ? fmtDuration(durSum / durSamples) : '--',
        fmtDuration(maxDur),
        bytesSamples > 0 ? fmtBytes(bytesSum / bytesSamples) : '--',
      ],
    });
  }

  function renderFooter(root, data) {
    const footer = el('footer', { class: 'report-footer' });
    footer.appendChild(
      el('span', null, 'Self-contained offline report generated by ox-plugin-stats'),
    );
    footer.appendChild(
      el('span', null, 'Window: ' + data.range_label + ' (' + data.range_id + ')'),
    );
    root.appendChild(footer);
  }

  function main() {
    const root = document.getElementById('app');
    const dataNode = document.getElementById('report-data');
    if (!root || !dataNode) return;

    let data;
    try {
      data = JSON.parse(dataNode.textContent || '{}');
    } catch (_err) {
      root.appendChild(
        el('div', { class: 'noscript-banner' }, 'Failed to parse embedded report payload.'),
      );
      return;
    }

    renderHeader(root, data);
    renderKpis(root, data.summary);
    renderHighlights(root, data.highlights);
    renderHeatmap(root, data.heatmap, data.summary);
    renderTrends(root, data.daily_trends);
    renderModelsTable(root, data.models, data.summary);
    renderToolsTable(root, data.tools, data.summary);
    renderFooter(root, data);
  }

  main();
})();
