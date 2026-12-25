import type { ToastContextValue } from "../../providers/toast";
import type { ChatContextValue } from "../../providers/chat";

export type CommandContext = {
    exit: () => void;
    copy: (text: string) => boolean;
    toast: ToastContextValue;
    chat: ChatContextValue;
    /** Text typed after the command, e.g. a title for /rename. Empty when none. */
    args: string;
};

export type Command = {
    name: string;
    description: string;
    value: string;
    /** Set when text after the command is meaningful, e.g. "title". */
    argument?: string;
    action: (ctx: CommandContext) => void | Promise<void>;
};
