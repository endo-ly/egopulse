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

function declarations(include: (path: string) => boolean): Declaration[] {
  return Object.entries(styles)
    .filter(([path]) => include(path))
    .flatMap(([path, css]) => {
      const text = withoutComments(css);
      return [...text.matchAll(/(?<=[{;]\s*)([\w-]+)\s*:\s*([^;{}]+);/g)].map((match) => ({
        at: `${path}:${text.slice(0, match.index).split("\n").length}`,
        property: match[1],
        value: match[2].replace(/\s+/g, " ").trim(),
      }));
    });
}

const components = declarations((path) => !isTokenFile(path));
const tokens = declarations(isTokenFile);
const show = ({ at, property, value }: Declaration) => `${at} ${property}: ${value}`;

const COLOR_LITERAL = /#[0-9a-f]{3,8}\b|\b(?:rgba?|hsla?|oklch|oklab|lab|lch|hwb)\(/i;

describe("component styles", () => {
  it("take_every_color_from_a_semantic_token", () => {
    const offenders = components.filter(({ value }) => COLOR_LITERAL.test(value));

    expect(offenders.map(show)).toEqual([]);
  });

  it("take_type_radius_layering_and_shadow_values_from_the_scale", () => {
    const allowed: Record<string, RegExp> = {
      // `em` sizes scale prose with its surroundings.
      "font-size": /^(var\(--(text|control-text)|max\(var\(--text|inherit$|[\d.]+em$)/,
      "font-weight": /^var\(--weight-/,
      "font-family": /^(var\(--font-|inherit$)/,
      "line-height": /^var\(--leading-/,
      "border-radius": /^(inherit|(0|var\(--radius-[\w]+\))( (0|var\(--radius-[\w]+\)))*)$/,
      "z-index": /^var\(--z-/,
      "box-shadow": /^(var\(--shadow-|(inset )?0 0 0 \d+px var\(--)/,
    };

    const offenders = components.filter(({ property, value }) => allowed[property]?.test(value) === false);

    expect(offenders.map(show)).toEqual([]);
  });

  it("take_gaps_and_padding_from_the_spacing_scale", () => {
    const offenders = components.filter(
      ({ property, value }) => /^(gap|row-gap|column-gap|padding|margin)/.test(property) && /\d+px/.test(value),
    );

    expect(offenders.map(show)).toEqual([]);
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
