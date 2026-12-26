import { describe, expect, it } from "vitest";

const styles = import.meta.glob<string>("../**/*.css", { query: "?raw", import: "default", eager: true });
const sources = import.meta.glob<string>(["/src/**/*.{ts,tsx}", "!/src/**/__tests__/**"], {
  query: "?raw",
  import: "default",
  eager: true,
});

const isTokenFile = (path: string) => path.includes("/tokens/");
const withoutComments = (css: string) => css.replace(/\/\*[\s\S]*?\*\//g, (text) => text.replace(/[^\n]/g, " "));

interface Declaration {
  at: string;
  property: string;
  value: string;
}

function parse(path: string, css: string): Declaration[] {
  const text = withoutComments(css);
  return [...text.matchAll(/(?<=[{;]\s*)([\w-]+)\s*:\s*([^;{}]+);/g)].map((match) => ({
    at: `${path}:${text.slice(0, match.index).split("\n").length}`,
    property: match[1],
    value: match[2].replace(/\s+/g, " ").trim(),
  }));
}

function declarations(include: (path: string) => boolean): Declaration[] {
  return Object.entries(styles)
    .filter(([path]) => include(path))
    .flatMap(([path, css]) => parse(path, css));
}

const components = declarations((path) => !isTokenFile(path));
const tokens = declarations(isTokenFile);

const COLOR_LITERAL = /#(?:[0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})\b|\b(?:rgba?|hsla?|oklch|oklab|lab|lch|hwb)\(/i;
const COLOR_NAME =
  /(?<![\w-])(?:black|white|gr[ae]y|silver|red|maroon|crimson|tomato|coral|salmon|orange|gold|yellow|olive|green|lime|teal|aqua|cyan|turquoise|blue|navy|indigo|purple|violet|magenta|fuchsia|pink|brown|beige|ivory|(?:dark|light|medium|deep|pale|hot|dodger|royal|sky|slate|steel)[a-z]+)(?![\w-])/i;

/** What each property must look like when its values come from the scale. */
const SCALES: Record<string, RegExp> = {
  // `em` sizes scale prose with its surroundings.
  "font-size": /^(var\(--(text|control-text)|max\(var\(--text|inherit$|[\d.]+em$)/,
  "font-weight": /^var\(--weight-/,
  "font-family": /^(var\(--font-|inherit$)/,
  "line-height": /^var\(--leading-/,
  "border-radius": /^(inherit|(0|var\(--radius-[\w]+\))( (0|var\(--radius-[\w]+\)))*)$/,
  "z-index": /^var\(--z-/,
  "box-shadow": /^(var\(--shadow-|(inset )?0 0 0 \d+px var\(--)/,
};

/**
 * Page widths are shared between screens and distinctive enough to recognize by
 * value. Other sizes belong to one component, where an equal number does not
 * mean the same thing, so they are not checked.
 */
const PAGE_WIDTHS = new Map(
  tokens
    .filter(({ property, value }) => property.startsWith("--layout-") && /^\d+px$/.test(value))
    .map(({ property, value }) => [value, property]),
);

const BREAKPOINTS = ["639px", "640px", "767px", "1023px"];
const unknownBreakpoint = (text: string) =>
  [...text.matchAll(/\((?:min|max)-width:\s*(\d+px)\)/g)].some((match) => !BREAKPOINTS.includes(match[1]));

function problemWith({ property, value }: Declaration): string | null {
  if (COLOR_LITERAL.test(value)) return "color literal";
  if (/color|background|border|outline|fill|stroke|shadow/.test(property) && COLOR_NAME.test(value)) return "color name";
  if (SCALES[property]?.test(value) === false) return "not from the scale";
  if (/^(gap|row-gap|column-gap|padding|margin)/.test(property) && /\d+px/.test(value)) return "spacing literal";
  if (property.startsWith("transition") && /\d+m?s\b/.test(value.replace("0.01ms", ""))) return "duration literal";
  if (/^(max-)?width$/.test(property)) {
    const named = value.match(/\d+px/g)?.find((size) => PAGE_WIDTHS.has(size));
    if (named) return `use ${PAGE_WIDTHS.get(named)}`;
  }
  return null;
}

function styleProblems(path: string, css: string): string[] {
  const found = parse(path, css).flatMap((declaration) => {
    const problem = problemWith(declaration);
    return problem ? [`${declaration.at} ${declaration.property}: ${declaration.value} (${problem})`] : [];
  });
  const text = withoutComments(css);
  const icons = [...text.matchAll(/(?:^|[\s>])svg\s*\{([^}]*)\}/g)].filter(([, body]) => /(?:width|height):\s*\d+px/.test(body));
  return [
    ...found,
    ...icons.map(([rule]) => `${path} ${rule.replace(/\s+/g, " ").trim()} (icon size literal)`),
    ...(unknownBreakpoint(text) ? [`${path} (unknown breakpoint)`] : []),
  ];
}

function sourceProblems(path: string, source: string): string[] {
  const code = source.replace(/\/\*[\s\S]*?\*\/|^\s*\/\/.*$/gm, "");
  return [
    COLOR_LITERAL.test(code) && "color literal",
    /style=\{\{[^}]*\d+px/.test(code) && "inline length",
    unknownBreakpoint(code) && "unknown breakpoint",
  ].flatMap((problem) => (problem ? [`${path} (${problem})`] : []));
}

describe("design values", () => {
  it("in_component_styles_come_from_tokens", () => {
    const problems = Object.entries(styles)
      .filter(([path]) => !isTokenFile(path))
      .flatMap(([path, css]) => styleProblems(path, css));

    expect(problems).toEqual([]);
  });

  it("in_components_come_from_tokens", () => {
    const problems = Object.entries(sources).flatMap(([path, source]) => sourceProblems(path, source));

    expect(problems).toEqual([]);
  });

  // The checks above pass just as well when they look at nothing.
  it.each([
    "color: #ff0000",
    "color: red",
    "border: 1px solid white",
    "background: rgb(0 0 0 / 50%)",
    "padding: 13px",
    "margin-top: -18px",
    "font-size: 13px",
    "border-radius: 5px",
    "z-index: 5",
    "max-width: 1040px",
    "width: min(260px, 80vw)",
    "transition: color 120ms ease",
  ])("style_check_rejects_%s", (declaration) => {
    expect(styleProblems("sample.css", `.sample { ${declaration}; }`)).toHaveLength(1);
  });

  it.each([
    "@media (max-width: 700px) { .sample { margin: 0; } }",
    ".sample svg { width: 16px; }",
  ])("style_check_rejects_%s", (css) => {
    expect(styleProblems("sample.css", css)).toHaveLength(1);
  });

  it.each(["height: 180px", "min-height: 24px", "grid-template-columns: 40px 1fr", "border: 1px solid transparent"])(
    "style_check_leaves_component_sizes_alone_%s",
    (declaration) => {
      expect(styleProblems("sample.css", `.sample { ${declaration}; }`)).toEqual([]);
    },
  );

  it.each([
    'const color = "#ff0000";',
    '<i style={{ width: "16px" }} />',
    'useMediaQuery("(max-width: 700px)")',
  ])("source_check_rejects_%s", (source) => {
    expect(sourceProblems("sample.tsx", source)).toHaveLength(1);
  });
});

describe("tokens", () => {
  const defined = new Set(tokens.filter(({ property }) => property.startsWith("--")).map(({ property }) => property));
  const everything = [...Object.values(styles).map(withoutComments), ...Object.values(sources)].join("\n");

  it("are_defined_wherever_they_are_used", () => {
    const local = new Set(components.filter(({ property }) => property.startsWith("--")).map((d) => d.property));

    const used = [...everything.matchAll(/var\((--[\w-]+)/g)].map((match) => match[1]);

    // `--color-chart-` is completed with a series number at run time.
    const missing = [...new Set(used)].filter(
      (name) => !defined.has(name) && !local.has(name) && name !== "--color-chart-",
    );
    expect(missing).toEqual([]);
  });

  it("are_all_used", () => {
    const unused = [...defined].filter((name) => {
      if (/^--color-chart-\d$/.test(name)) return false;
      return !new RegExp(`(var\\(|["'\`])${name}(?![\\w-])`).test(everything);
    });

    expect(unused).toEqual([]);
  });
});

describe("dark theme contrast", () => {
  const values = new Map(tokens.map(({ property, value }) => [property, value]));

  const resolve = (name: string): string => {
    const value = values.get(name) ?? "";
    const reference = value.match(/^var\((--[\w-]+)\)$/);
    return reference ? resolve(reference[1]) : value;
  };

  const luminance = (hex: string): number => {
    const [r, g, b] = [1, 3, 5].map((start) => {
      const channel = Number.parseInt(hex.slice(start, start + 2), 16) / 255;
      return channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };

  const contrast = (a: string, b: string): number => {
    const [dark, light] = [luminance(resolve(a)), luminance(resolve(b))].sort((x, y) => x - y);
    return (light + 0.05) / (dark + 0.05);
  };

  const surfaces = ["--color-bg", "--color-surface", "--color-surface-raised", "--color-surface-sunken"];

  it("body_text_reads_at_the_enhanced_level_on_every_surface", () => {
    for (const surface of surfaces) expect(contrast("--color-text", surface)).toBeGreaterThanOrEqual(7);
  });

  it.each([
    "--color-text-muted",
    "--color-text-subtle",
    "--color-accent",
    "--color-success",
    "--color-warning",
    "--color-danger",
  ])("%s_is_readable_on_every_surface", (color) => {
    for (const surface of surfaces) expect(contrast(color, surface)).toBeGreaterThanOrEqual(4.5);
  });

  it.each([
    ["--color-on-primary", "--color-primary"],
    ["--color-on-primary", "--color-primary-hover"],
    ["--color-on-bubble-user", "--color-bubble-user"],
  ])("%s_is_readable_on_%s", (text, background) => {
    expect(contrast(text, background)).toBeGreaterThanOrEqual(4.5);
  });

  it("checkbox_edges_and_the_focus_ring_stand_out_from_every_surface", () => {
    for (const surface of surfaces) {
      expect(contrast("--color-border-control", surface)).toBeGreaterThanOrEqual(3);
      expect(contrast("--color-accent", surface)).toBeGreaterThanOrEqual(3);
    }
  });
});
