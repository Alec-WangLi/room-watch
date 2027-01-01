# rw/ui · room-watch 前端（Vite + 原生 TypeScript）

五页桌面界面（概览 / 事件 / 相册 / 人物 / 设置）+ 首次使用向导 + 自检（`invoke('ui_ready')`）。
不引 React / 组件库等重型依赖（当前依赖仅 `@tauri-apps/api`；`@tauri-apps/cli` 为可选 devDependency）。
页面逻辑自 P3a 起经 P3b/P3c/P3d 与 T1–T9 多批迭代，全部集中在 `src/main.ts` 单文件；数据一律经 Tauri `invoke` 调 rw-app IPC，浏览器直开（`vite preview`）时优雅降级显示「后端不可达」。

## 命令

```bash
cd "C:/Users/Alec/Documents/WorkBuddy Data/room-watch开发/rw/ui"
npm install            # 安装产物 node_modules/ 不入库
npm run dev            # 开发服务 http://127.0.0.1:5173（配 rw-app --no-default-features）
npm run build          # tsc --noEmit && vite build → dist/（Tauri frontendDist 指向这里）
npm run preview        # 本地预览 dist（非 Tauri 环境 invoke 会失败并显示「后端不可达」，属预期）
```

脚本：`dev` / `build` / `preview`（`package.json`）。Node 实测 v22.22.2、npm 10.9.7。

## 结构

```
index.html          页面骨架（五页 tab + 人物/事件弹窗与向导容器，<title>room-watch</title>）
src/main.ts         全部页面逻辑：轮询状态、事件/相册分页与筛选、人物标记（owner/family/guest/known/stranger/blocked/ignored）、
                    设置读写（config.local.yaml）、向导、自检 IPC（P3a→T9 迭代）
src/style.css       基础 token：深/浅两套 CSS 变量 + 字体栈（摘自 work/mockups/ui-draft.html）
src/vite-env.d.ts   声明 *.css 副作用导入（TS 7 需要）
vite.config.ts      host 127.0.0.1、port 5173、strictPort、outDir dist
tsconfig.json       strict、ES2022、moduleResolution bundler
```

## 约定

- 字体栈、颜色/圆角/阴影变量统一走 `src/style.css` 的 `:root[data-theme="dark|light"]`。
- 后端调用统一走 `@tauri-apps/api/core` 的 `invoke`；浏览器直开（`vite preview`）时调用失败需优雅降级（catch 后显示错误，不抛白屏）。
- 构建产物 `dist/` 被 `rw-app` 内嵌；改完前端必须 `npm run build` 后重新链接 `rw-app`。
