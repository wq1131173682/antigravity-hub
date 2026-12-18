import { AlertTriangle, CheckCircle, XCircle, Info } from 'lucide-react';
import Dialog from './Dialog';
import { useTranslation } from 'react-i18next';

export type ModalType = 'confirm' | 'success' | 'error' | 'info';

interface ModalDialogProps {
    isOpen: boolean;
    title: string;
    message?: string;
    children?: React.ReactNode;
    type?: ModalType;
    onConfirm: () => void;
    onCancel?: () => void;
    confirmText?: string;
    cancelText?: string;
    isDestructive?: boolean;
}

export default function ModalDialog({
    isOpen,
    title,
    message,
    children,
    type = 'confirm',
    onConfirm,
    onCancel,
    confirmText,
    cancelText,
    isDestructive = false
}: ModalDialogProps) {
    const { t } = useTranslation();
    const finalConfirmText = confirmText || t('common.confirm');
    const finalCancelText = cancelText || t('common.cancel');

    const getIcon = () => {
        switch (type) {
            case 'success':
                return <CheckCircle className="w-7 h-7 text-green-500" />;
            case 'error':
                return <XCircle className="w-7 h-7 text-red-500" />;
            case 'info':
                return <Info className="w-7 h-7 text-blue-500" />;
            case 'confirm':
            default:
                return isDestructive ? <AlertTriangle className="w-7 h-7 text-red-500" /> : <AlertTriangle className="w-7 h-7 text-blue-500" />;
        }
    };

    const getIconBg = () => {
        switch (type) {
            case 'success': return 'bg-green-50 dark:bg-green-900/20';
            case 'error': return 'bg-red-50 dark:bg-red-900/20';
            case 'info': return 'bg-blue-50 dark:bg-blue-900/20';
            case 'confirm': default: return isDestructive ? 'bg-red-50 dark:bg-red-900/20' : 'bg-blue-50 dark:bg-blue-900/20';
        }
    };

    const showCancel = type === 'confirm' && onCancel;
    // Escape / backdrop click must never mean "confirm". On a confirm dialog it
    // is the cancel action, and a confirm dialog that has no `onCancel` cannot
    // be dismissed by Esc at all. success/error/info have a single
    // dismiss-only button, so closing them through it is safe.
    const handleClose = type === 'confirm' ? (onCancel ?? (() => {})) : onConfirm;

    return (
        <Dialog
            open={isOpen}
            onClose={handleClose}
            labelledBy="modal-dialog-title"
            className="max-w-sm p-0 overflow-hidden animate-enter"
        >
            <div className="flex flex-col items-center text-center p-6 pt-8">
                <div className={`w-14 h-14 rounded-full flex items-center justify-center mb-4 shadow-sm ${getIconBg()}`}>
                    {getIcon()}
                </div>

                <h3 id="modal-dialog-title" className="text-xl font-bold text-gray-900 dark:text-base-content mb-2 text-balance">{title}</h3>

                {children ? (
                    <div className="w-full text-left mb-8 px-1">
                        {children}
                    </div>
                ) : (
                    <p className="text-gray-500 dark:text-gray-400 text-sm mb-8 leading-relaxed px-4 text-pretty">{message}</p>
                )}

                <div className="flex gap-3 w-full">
                    {showCancel && (
                        <button
                            className="flex-1 px-4 py-2.5 bg-gray-100 dark:bg-base-200 text-gray-700 dark:text-gray-300 font-medium rounded-xl hover:bg-gray-200 dark:hover:bg-base-300 transition-colors"
                            onClick={onCancel}
                        >
                            {finalCancelText}
                        </button>
                    )}
                    <button
                        className={`flex-1 px-4 py-2.5 text-white font-medium rounded-xl shadow-md transition-colors ${isDestructive && type === 'confirm'
                        ? 'bg-red-500 hover:bg-red-600'
                        : 'bg-blue-500 hover:bg-blue-600'
                        }`}
                        onClick={onConfirm}
                    >
                        {finalConfirmText}
                    </button>
                </div>
            </div>
        </Dialog>
    );
}
