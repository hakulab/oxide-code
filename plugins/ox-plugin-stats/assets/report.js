'use strict';

(() => {
  const nextSortDirection = (current, type) => {
    if (current === 'ascending') {
      return 'descending';
    }
    if (current === 'descending') {
      return 'ascending';
    }
    return type === 'string' ? 'ascending' : 'descending';
  };

  const initSortableTables = () => {
    for (const table of document.querySelectorAll('table[data-sortable]')) {
      const tbody = table.tBodies[0];
      const headers = Array.from(table.querySelectorAll('thead th[data-sort-type]'));
      if (!tbody || headers.length === 0) {
        continue;
      }

      const sortByColumn = (colIndex, header) => {
        const type = header.getAttribute('data-sort-type') || 'number';
        const dir = nextSortDirection(header.getAttribute('aria-sort'), type);

        const rows = Array.from(tbody.rows).sort((a, b) => {
          const av = a.cells[colIndex]?.getAttribute('data-sort-value') ?? null;
          const bv = b.cells[colIndex]?.getAttribute('data-sort-value') ?? null;
          if (av === null && bv === null) {
            return 0;
          }
          if (av === null) {
            return 1;
          }
          if (bv === null) {
            return -1;
          }
          const cmp = type === 'string' ? av.localeCompare(bv) : Number(av) - Number(bv);
          return dir === 'ascending' ? cmp : -cmp;
        });

        tbody.replaceChildren(...rows);

        const glyph = dir === 'ascending' ? '^' : 'v';
        for (const th of headers) {
          const active = th === header;
          th.setAttribute('aria-sort', active ? dir : 'none');
          const ind = th.querySelector('.sort-indicator');
          if (ind) {
            ind.textContent = active ? glyph : '';
          }
        }
      };

      headers.forEach((th, idx) => {
        th.querySelector('.sort-btn')?.addEventListener('click', () => sortByColumn(idx, th));
      });
    }
  };

  const initHeatmap = () => {
    for (const root of document.querySelectorAll('[data-heatmap]')) {
      const scroll = root.querySelector('[data-heatmap-scroll]');
      const detail = root.querySelector('#heatmap-detail');
      const cells = Array.from(root.querySelectorAll('.heat-cell'));
      if (cells.length === 0) {
        continue;
      }

      const setRoving = (idx, press) => {
        cells.forEach((cell, i) => {
          cell.setAttribute('tabindex', i === idx ? '0' : '-1');
          if (press) {
            cell.setAttribute('aria-pressed', i === idx ? 'true' : 'false');
          }
        });
      };

      const updateDetail = (idx, press) => {
        const cell = cells[idx];
        if (!cell) {
          return;
        }
        if (detail) {
          detail.textContent = cell.getAttribute('data-detail') || '';
        }
        if (press) {
          setRoving(idx, true);
        }
      };

      const last = cells.length - 1;
      const move = {
        ArrowDown: (i) => Math.min(last, i + 1),
        ArrowUp: (i) => Math.max(0, i - 1),
        ArrowRight: (i) => Math.min(last, i + 7),
        ArrowLeft: (i) => Math.max(0, i - 7),
        Home: () => 0,
        End: () => last,
      };

      cells.forEach((cell, idx) => {
        cell.addEventListener('mouseenter', () => updateDetail(idx, false));
        cell.addEventListener('focus', () => updateDetail(idx, false));
        cell.addEventListener('click', () => updateDetail(idx, true));
        cell.addEventListener('keydown', (ev) => {
          const target = move[ev.key]?.(idx);
          if (target !== undefined) {
            ev.preventDefault();
            setRoving(target, false);
            cells[target].focus();
          }
        });
      });

      if (scroll) {
        const scrollToEnd = () => {
          scroll.scrollLeft = scroll.scrollWidth;
        };
        scrollToEnd();
        if (typeof requestAnimationFrame === 'function') {
          requestAnimationFrame(scrollToEnd);
        }
      }
    }
  };

  initSortableTables();
  initHeatmap();
})();
