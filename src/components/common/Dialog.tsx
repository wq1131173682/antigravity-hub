import { useEffect, useRef } from'react';
import { createPortal } from'react-dom';

interface DialogProps {
 /** Whether the dialog is mounted. Parent keeps calling hooks unconditionally. */
 open: boolean;
 onClose: () => void;
 /** id of the element that names the dialog (usually the <h3>). */
 labelledBy?: string;
 /** Sizing / layout extras, e.g."max-w-md"or"max-w-lg max-h-[80vh] flex flex-col". */
 className?: string;
 closeOnBackdrop?: boolean;
 children: React.ReactNode;
}

const FOCUSABLE =
'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

/**
 * The one dialog base used across the app.
 *
 * Before this existed each screen hand-rolled its own overlay, so every modal
 * was missing the same things: no role/aria-modal (screen readers announced a
 * plain div), no Escape handling, focus stayed behind the overlay, and closing
 * dropped the caret back to the top of the document. Being a real dialog is a
 * correctness requirement, not a polish item.
 */
export default function Dialog({
 open,
 onClose,
 labelledBy,
 className ='max-w-md',
 closeOnBackdrop = true,
 children,
}: DialogProps) {
 const panelRef = useRef<HTMLDivElement>(null);
 const restoreRef = useRef<HTMLElement | null>(null);

 useEffect(() => {
 if (!open) return;

 restoreRef.current = document.activeElement as HTMLElement | null;
 const panel = panelRef.current;
 const firstFocusable = panel?.querySelectorAll<HTMLElement>(FOCUSABLE)[0];
 (firstFocusable ?? panel)?.focus();

 const onKeyDown = (event: KeyboardEvent) => {
 if (event.key ==='Escape') {
 event.stopPropagation();
 onClose();
 return;
 }
 if (event.key !=='Tab' || !panel) return;

 const nodes = Array.from(panel.querySelectorAll<HTMLElement>(FOCUSABLE))
 .filter(node => node.offsetParent !== null);
 if (nodes.length === 0) return;

 const first = nodes[0];
 const last = nodes[nodes.length - 1];
 const active = document.activeElement;

 if (event.shiftKey && (active === first || active === panel)) {
 event.preventDefault();
 last.focus();
 } else if (!event.shiftKey && active === last) {
 event.preventDefault();
 first.focus();
 }
 };

 // Capture phase: dialogs sit above the page, so their Escape must win
 // over whatever the page listens for.
 document.addEventListener('keydown', onKeyDown, true);
 const previousOverflow = document.body.style.overflow;
 document.body.style.overflow ='hidden';

 return () => {
 document.removeEventListener('keydown', onKeyDown, true);
 document.body.style.overflow = previousOverflow;
 restoreRef.current?.focus?.();
 };
 }, [open, onClose]);

 if (!open) return null;

 return createPortal(
 <div className="fixed inset-0 z-overlay flex items-center justify-center bg-black/40">
 <div
 className="absolute inset-0"
 aria-hidden="true"
 onClick={closeOnBackdrop ? onClose : undefined}
 />
 <div
 ref={panelRef}
 role="dialog"
 aria-modal="true"
 aria-labelledby={labelledBy}
 tabIndex={-1}
 className={`relative bg-white dark:bg-base-100 rounded-xl shadow-xl w-full mx-4 p-5 border border-gray-200 dark:border-base-300 ${className}`}
 >
 {children}
 </div>
 </div>,
 document.body
 );
}
