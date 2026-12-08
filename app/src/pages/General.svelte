<script lang="ts">
  import { onMount } from "svelte";
  import { app, save, refreshPerms } from "../lib/store.svelte";
  import { call } from "../lib/api";
  import Perms from "./Perms.svelte";

  let { rerun }: { rerun: () => void } = $props();
  const s = $derived(app.s!);
  const info = $derived(app.info!);
  const u = $derived(app.update);
  const THEMES: [string, string][] = [["system", "跟随系统"], ["light", "浅色"], ["dark", "深色"]];

  let needRestart = $state(false);

  function toggleHardwareAcceleration() {
    save({ hardwareAcceleration: !s.hardwareAcceleration });
    needRestart = true;
  }

  onMount(() => {
    const iv = setInterval(refreshPerms, 1000);
    return () => clearInterval(iv);
  });
</script>

<h2>通用</h2>
<div class="sub">启动、权限与更新。</div>
<div class="group">
  <div class="row">
    <div class="lbl">开机自动启动</div>
    <button class="sw" class:on={s.autostart} onclick={() => save({ autostart: !s.autostart })} aria-label="开机自动启动"></button>
  </div>
  {#if info.platform === "win"}
    <div class="row">
      <div class="lbl">硬件加速（GPU 渲染）<small>关闭后界面与悬浮窗完全走 CPU 软件渲染，不占用显卡（修改后需重启生效）</small></div>
      {#if needRestart}
        <button class="btn pri" onclick={() => call("restart_app")}>立即重启</button>
      {/if}
      <button class="sw" class:on={s.hardwareAcceleration} onclick={toggleHardwareAcceleration} aria-label="硬件加速"></button>
    </div>
  {/if}
  <div class="row">
    <div class="lbl">界面外观</div>
    <div class="segc">
      {#each THEMES as [k, v]}<button class:on={s.theme === k} onclick={() => save({ theme: k })}>{v}</button>{/each}
    </div>
  </div>
</div>
{#if info.platform === "mac"}
  <h3>权限</h3>
  <div class="group"><Perms /></div>
{/if}
<h3>关于</h3>
<div class="group">
  <div class="row">
    <div class="lbl">VoiceKey {info.version} (定制版)<small>{info.platform === "mac" ? "macOS" : "Windows"} · {info.arch} · 已禁用官方自动更新</small></div>
  </div>
  <div class="row">
    <div class="lbl">重新运行首次引导</div>
    <button class="btn" onclick={rerun}>打开</button>
  </div>
</div>
