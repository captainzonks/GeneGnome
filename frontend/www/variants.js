// ==============================================================================
// variants.js - Variant Review Page
// ==============================================================================
// Description: Shows sourced variant cards beside the user's own genotypes,
//              fetched with the same token or job ID and password as the dashboard
// Author: Matt Barham
// Created: 2026-12-03
// Version: 1.0.0
// ==============================================================================

const GROUPS = [
    { category: 'trait', title: 'Traits' },
    { category: 'health', title: 'Health' },
];

const SOURCE_LABELS = {
    Genotyped: 'Genotyped in your 23andMe file',
    Imputed: 'Imputed',
    ImputedLowQual: 'Imputed, low quality: treat as unreliable',
    Missing: 'No call in your files',
};

const state = { cards: [], calls: new Map(), revealed: new Set(), ready: false };

document.addEventListener('DOMContentLoaded', () => {
    const params = new URLSearchParams(window.location.search);
    state.token = params.get('token');
    state.job = params.get('job');
    if (!state.token && !state.job) {
        document.getElementById('jobIdGroup').style.display = 'block';
        document.getElementById('jobIdInput').required = true;
    }
    document.getElementById('passwordForm').addEventListener('submit', handleAuth);
    window.addEventListener('hashchange', renderSelected);
});

async function handleAuth(event) {
    event.preventDefault();
    const password = document.getElementById('password').value.trim();
    const button = document.getElementById('authBtn');
    if (!password) return;

    const job = state.job || document.getElementById('jobIdInput').value.trim();
    if (!state.token && !job) return;
    const query = `password=${encodeURIComponent(password)}`;
    const url = state.token
        ? `/api/genetics/visualization?token=${encodeURIComponent(state.token)}&${query}`
        : `/api/genetics/jobs/${encodeURIComponent(job)}/visualization?${query}`;

    button.disabled = true;
    button.textContent = 'Loading...';
    try {
        const response = await fetch(url);
        if (!response.ok) {
            const body = await response.json().catch(() => null);
            showError(response.status === 404
                ? 'No results are available for this job.'
                : body?.error || response.statusText);
            return;
        }
        const results = await response.json();
        const content = await fetchCards();
        state.cards = content.cards;
        const calls = results.variant_calls || [];
        state.calls = new Map(calls.map((call) => [call.rsid, call]));
        document.getElementById('oldJobNotice').style.display = calls.length ? 'none' : 'block';
        document.getElementById('authForm').style.display = 'none';
        document.getElementById('review').style.display = 'block';
        state.ready = true;
        renderOutline();
        renderSelected();
    } catch (error) {
        console.error(error);
        showError('Failed to load the variant review. Please try again.');
    } finally {
        button.disabled = false;
        button.textContent = 'View Variants';
    }
}

async function fetchCards() {
    const response = await fetch('data/variant_cards.json?v=20261203');
    if (!response.ok) throw new Error(`variant cards: HTTP ${response.status}`);
    return response.json();
}

function showError(message) {
    document.getElementById('authForm').style.display = 'none';
    document.getElementById('errorState').style.display = 'block';
    document.getElementById('errorMessage').textContent = message;
}

// Builds an element; text is always set as text, never parsed as HTML
function el(tag, attributes = {}, ...children) {
    const node = document.createElement(tag);
    for (const [name, value] of Object.entries(attributes)) node.setAttribute(name, value);
    node.append(...children.filter((child) => child !== null && child !== undefined));
    return node;
}

function externalLink(url, text) {
    if (!/^https:\/\//.test(url || '')) return el('span', {}, text);
    return el('a', { href: url, target: '_blank', rel: 'noopener noreferrer' }, text);
}

function selectedCard() {
    const id = window.location.hash.slice(1);
    return state.cards.find((card) => card.id === id) || state.cards[0];
}

function renderOutline() {
    const outline = document.getElementById('outline');
    outline.replaceChildren(...GROUPS.flatMap((group) => [
        el('h3', {}, group.title),
        el('ul', {}, ...state.cards
            .filter((card) => card.category === group.category)
            .map((card) => el('li', {}, el('a', { href: `#${card.id}`, 'data-id': card.id }, card.title)))),
    ]));
}

function renderSelected() {
    if (!state.ready) return;
    const card = selectedCard();
    for (const link of document.querySelectorAll('#outline a')) {
        if (link.dataset.id === card.id) link.setAttribute('aria-current', 'true');
        else link.removeAttribute('aria-current');
    }
    const numbers = new Map(card.sources.map((source, index) => [source.id, index + 1]));
    const cite = (ids) => el('sup', {}, `[${ids.map((id) => numbers.get(id)).join(', ')}]`);
    const hidden = card.category === 'health' && !state.revealed.has(card.id);
    const variants = card.variants
        .map((v) => `${v.rsid} (chr${String(v.chromosome).replace('chr', '')}:${v.position_grch37}, ${v.ref}>${v.alt})`)
        .join('; ');

    document.getElementById('card').replaceChildren(
        el('h2', {}, card.title),
        el('p', { class: 'muted' }, `Gene ${card.gene}. GRCh37 forward strand: ${variants}`),
        el('p', {}, ...card.summary.flatMap((item) => [item.text, cite(item.sources), ' '])),
        hidden ? revealPrompt(card) : yourResult(card),
        el('div', { class: 'figures' }, ...(card.images || []).map(figure)),
        el('h3', {}, 'Genotypes'),
        genotypeTable(card, cite, hidden),
        el('h3', {}, 'Statistics'),
        statisticsBox(card, cite),
        ...(card.quotes || []).map((q) => el('blockquote', {}, `“${q.text}”`, cite([q.source]))),
        el('h3', {}, 'Caveats'),
        el('ul', {}, ...card.caveats.map((item) => el('li', {}, item.text, cite(item.sources)))),
        el('h3', {}, 'Sources'),
        el('ol', { class: 'sources' }, ...card.sources.map(sourceItem)),
    );
}

function revealPrompt(card) {
    const button = el('button', { type: 'button', class: 'btn-primary' }, 'Show my result');
    button.addEventListener('click', () => {
        state.revealed.add(card.id);
        renderSelected();
    });
    return el('div', { class: 'your-result' },
        el('p', {}, 'This result relates to health. It stays hidden until you choose to see it.'),
        button);
}

function yourResult(card) {
    const rows = card.variants.map((variant) => {
        const call = state.calls.get(variant.rsid);
        const alleles = call?.alleles || 'No result';
        const detail = [SOURCE_LABELS[call?.source] || SOURCE_LABELS.Missing];
        if (call?.imputation_quality != null) detail.push(`R² ${call.imputation_quality.toFixed(2)}`);
        return el('li', {}, `${variant.rsid}: `, el('strong', {}, alleles), ` — ${detail.join(', ')}`);
    });
    return el('div', { class: 'your-result' }, el('h3', {}, 'Your result'), el('ul', {}, ...rows), verdict(card));
}

const sortAlleles = (alleles) => [...alleles].sort().join('');

function matchingGenotypes(card) {
    return card.genotypes.filter((genotype) => Object.entries(genotype.match).every(([rsid, alleles]) => {
        const own = state.calls.get(rsid)?.alleles;
        return own && sortAlleles(own) === sortAlleles(alleles);
    }));
}

function verdict(card) {
    const matches = matchingGenotypes(card);
    if (matches.length) return el('p', {}, matches.map((m) => m.effect).join(' '));
    const needed = new Set(card.genotypes.flatMap((g) => Object.keys(g.match)));
    const complete = [...needed].every((rsid) => state.calls.get(rsid)?.alleles);
    return el('p', {}, complete
        ? 'This combination is not described on this card.'
        : 'Your files do not hold every call needed to read this card.');
}

function genotypeTable(card, cite, hidden) {
    const own = hidden ? [] : matchingGenotypes(card);
    return el('table', {}, el('tbody', {}, ...card.genotypes.map((genotype) => el(
        'tr',
        own.includes(genotype) ? { class: 'own' } : {},
        el('th', { scope: 'row' }, genotype.alleles, own.includes(genotype) ? el('span', { class: 'tag' }, 'You') : null),
        el('td', {}, genotype.effect, cite(genotype.sources)),
    ))));
}

function statisticsBox(card, cite) {
    return el('div', { class: 'statistics' }, el('table', {}, el('tbody', {}, ...card.statistics.map((stat) => el(
        'tr',
        {},
        el('th', { scope: 'row' }, stat.label, el('div', { class: 'muted' }, stat.population)),
        el('td', {}, el('strong', {}, stat.value), cite([stat.source]),
            el('details', {}, el('summary', {}, 'Source text'), `“${stat.evidence}”`)),
    )))));
}

function figure(image) {
    return el('figure', {},
        el('img', { src: image.file, alt: image.caption, loading: 'lazy' }),
        el('figcaption', {}, `${image.caption} `,
            externalLink(image.page_url, image.author), ', ',
            externalLink(image.license_url, image.license)));
}

function sourceItem(source) {
    const details = [source.authors, source.journal, source.year].filter(Boolean).join('. ');
    const ids = [source.pmid && `PMID ${source.pmid}`, source.doi && `doi:${source.doi}`]
        .filter(Boolean).join(', ');
    return el('li', {}, externalLink(source.url, source.title),
        ` ${details}. ${ids} (accessed ${source.accessed})`);
}
