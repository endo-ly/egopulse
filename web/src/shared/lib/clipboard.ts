/**
 * Copies plain text to the clipboard. Falls back to `document.execCommand("copy")`
 * when the async Clipboard API is unavailable (e.g. non-HTTPS LAN origins) or rejects.
 */
export function copyText(text: string): Promise<boolean> {
  if (navigator.clipboard?.writeText) {
    return navigator.clipboard.writeText(text).then(
      () => true,
      () => copyWithExecCommand(text),
    );
  }
  return Promise.resolve(copyWithExecCommand(text));
}

function copyWithExecCommand(text: string): boolean {
  const previousActive =
    document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const textarea = document.createElement("textarea");
  textarea.value = text;
  textarea.setAttribute("readonly", "");
  textarea.style.position = "fixed";
  textarea.style.top = "0";
  textarea.style.left = "0";
  textarea.style.fontSize = "16px";
  textarea.style.opacity = "0";
  textarea.style.pointerEvents = "none";
  document.body.appendChild(textarea);
  textarea.select();
  textarea.setSelectionRange(0, text.length);
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    textarea.remove();
    previousActive?.focus({ preventScroll: true });
  }
}
