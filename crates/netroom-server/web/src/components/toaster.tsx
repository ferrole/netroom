import { Toaster as Sonner } from "sonner";

/** 全局 toast 容器：主题跟随 App 的深浅色状态（sonner 单例，任意处 toast()）。 */
export function Toaster(props: { dark: boolean }) {
  return (
    <Sonner
      theme={props.dark ? "dark" : "light"}
      position="top-center"
      richColors
      closeButton
      toastOptions={{
        classNames: {
          toast:
            "rounded-xl border-border/60 shadow-lg backdrop-blur text-sm",
        },
      }}
    />
  );
}
