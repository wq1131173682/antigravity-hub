import { useState, useEffect, useRef, useCallback } from 'react';
import { useTranslation } from 'react-i18next';
import { CheckCircle, XCircle, Info, AlertTriangle, X } from 'lucide-react';

export type ToastType = 'success' | 'error' | 'info' | 'warning';

export interface ToastProps {
    id: string;
    message: string;
    type: ToastType;
    duration?: number;
    onClose: (id: string) => void;
}

const Toast = ({ id, message, type, duration = 3000, onClose }: ToastProps) => {
    const { t } = useTranslation();
    const [isVisible, setIsVisible] = useState(false);
    // The 300ms exit delay used to be a bare setTimeout that the effect never
    // cleaned up, and the close button scheduled a second one — so a manually
    // closed toast could call onClose twice (once after unmount).
    const dismissTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
    const closedRef = useRef(false);

    const dismiss = useCallback(() => {
        if (closedRef.current) return;
        closedRef.current = true;
        setIsVisible(false);
        dismissTimer.current = setTimeout(() => onClose(id), 300); // wait for the transition
    }, [id, onClose]);

    useEffect(() => {
        // Exciting entrance
        const raf = requestAnimationFrame(() => setIsVisible(true));
        const timer = duration > 0 ? setTimeout(dismiss, duration) : null;

        return () => {
            cancelAnimationFrame(raf);
            if (timer) clearTimeout(timer);
            if (dismissTimer.current) clearTimeout(dismissTimer.current);
        };
    }, [duration, dismiss]);

    const getIcon = () => {
        switch (type) {
            case 'success': return <CheckCircle className="w-5 h-5 text-green-500" />;
            case 'error': return <XCircle className="w-5 h-5 text-red-500" />;
            case 'warning': return <AlertTriangle className="w-5 h-5 text-yellow-500" />;
            case 'info': default: return <Info className="w-5 h-5 text-blue-500" />;
        }
    };

    const getStyles = () => {
        switch (type) {
            case 'success': return 'border-green-100 dark:border-green-900/30 bg-white dark:bg-base-100';
            case 'error': return 'border-red-100 dark:border-red-900/30 bg-white dark:bg-base-100';
            case 'warning': return 'border-yellow-100 dark:border-yellow-900/30 bg-white dark:bg-base-100';
            case 'info': default: return 'border-blue-100 dark:border-blue-900/30 bg-white dark:bg-base-100';
        }
    };

    return (
        <div
            className={`flex items-center gap-3 px-4 py-3 rounded-xl shadow-lg border transition-[opacity,transform] duration-300 transform max-w-[calc(100vw-2rem)] ${getStyles()} ${isVisible ? 'opacity-100 translate-y-0' : 'opacity-0 translate-y-2'}`}
        >
            {getIcon()}
            <p className="flex-1 min-w-0 text-sm font-medium text-gray-700 dark:text-base-content break-words">{message}</p>
            <button
                onClick={dismiss}
                className="shrink-0 text-gray-500 dark:text-gray-400 hover:text-gray-700 dark:hover:text-gray-200 transition-colors rounded"
                aria-label={t('common.close')}
            >
                <X className="w-4 h-4" />
            </button>
        </div>
    );
};

export default Toast;
