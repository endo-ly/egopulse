/** Colors for a categorical diagram (pie slices, git branches, mindmap levels). */
const SERIES_PREFIXES = ["git", "cScale"];
const SERIES_LENGTH = 8;

/**
 * Mermaid bakes colors into the SVG it generates and parses them itself, so it
 * needs resolved values of opaque tokens rather than `var()` references.
 */
export function mermaidThemeVariables(): Record<string, string | boolean> {
  const styles = getComputedStyle(document.documentElement);
  const token = (name: string) => styles.getPropertyValue(name).trim();

  const variables: Record<string, string> = {
    fontFamily: token("--font-sans"),
    background: token("--color-surface-sunken"),
    primaryColor: token("--color-surface-raised"),
    primaryTextColor: token("--color-text"),
    primaryBorderColor: token("--color-border-control"),
    secondaryColor: token("--color-surface"),
    tertiaryColor: token("--color-surface"),
    lineColor: token("--color-text-subtle"),
    textColor: token("--color-text"),
    noteBkgColor: token("--color-surface"),
    noteTextColor: token("--color-text-muted"),
    noteBorderColor: token("--color-border-control"),
    errorBkgColor: token("--color-surface-raised"),
    errorTextColor: token("--color-danger"),
    pieStrokeColor: token("--color-surface-sunken"),
    pieOuterStrokeColor: token("--color-surface-sunken"),
    pieSectionTextColor: token("--color-text-strong"),
  };
  for (let i = 0; i < SERIES_LENGTH; i += 1) {
    const color = token(`--color-chart-${i + 1}`);
    variables[`pie${i + 1}`] = color;
    for (const prefix of SERIES_PREFIXES) variables[`${prefix}${i}`] = color;
  }

  return {
    darkMode: token("color-scheme") !== "light",
    ...Object.fromEntries(Object.entries(variables).filter(([, value]) => value !== "")),
  };
}
