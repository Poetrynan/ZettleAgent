import type { KeyboardEvent } from 'react';

/**
 * Keyboard activation for an element that acts as a button but is not a
 * `<button>` (a clickable row, tile, tab or menu item kept as a `div` for its
 * layout). Pair it with `role="button"` and `tabIndex={0}`:
 *
 *   <div role="button" tabIndex={0} onClick={open} onKeyDown={activateOnKey}>
 *
 * Enter and Space call the element's own `click()`, so the existing onClick
 * runs unchanged (same handler, same event shape) instead of a second copy of
 * the logic. Keys pressed inside a nested control (an input, an inner button)
 * are left alone.
 */
export function activateOnKey(e: KeyboardEvent<HTMLElement>): void {
  if (e.target !== e.currentTarget || e.defaultPrevented || e.repeat || e.nativeEvent.isComposing) return;
  if (e.currentTarget.getAttribute('aria-disabled') === 'true') return;
  if (e.currentTarget.getAttribute('role') === 'link' && e.key !== 'Enter') return;
  if (e.key === 'Enter' || e.key === ' ' || e.key === 'Spacebar') {
    e.preventDefault();
    e.currentTarget.click();
  }
}
