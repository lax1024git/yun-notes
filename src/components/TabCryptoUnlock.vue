<script setup lang="ts">
import { computed, nextTick, ref, watch } from 'vue'
import { errorMessage } from '../api/tauri'
import { tabHasOwnCrypto, useWorkspaceStore } from '../stores/workspace'

const workspace = useWorkspaceStore()

const password = ref('')
const password2 = ref('')
const currentPassword = ref('')
const error = ref('')
const busy = ref(false)
const inputRef = ref<HTMLInputElement | null>(null)

const tab = computed(() => workspace.pendingCryptoUnlockTab)
const open = computed(() => !!tab.value)
/** First-time: no verify on tab yet — must set before using the workspace */
const isSetup = computed(() => !!tab.value && !tabHasOwnCrypto(tab.value))

watch(open, async (v) => {
  if (!v) return
  password.value = ''
  password2.value = ''
  currentPassword.value = ''
  error.value = ''
  await nextTick(() => inputRef.value?.focus())
})

function onClose() {
  if (busy.value) return
  // New tab / first setup: cannot skip — must set encryption password
  if (isSetup.value) {
    error.value = '首次打开此工作区必须先设置加密密码'
    return
  }
  workspace.dismissPendingCrypto()
  password.value = ''
  password2.value = ''
  currentPassword.value = ''
  error.value = ''
}

async function submit() {
  if (!tab.value || busy.value) return
  error.value = ''

  if (isSetup.value) {
    if (password.value.length < 8) {
      error.value = '加密密码至少 8 个字符'
      return
    }
    if (password.value !== password2.value) {
      error.value = '两次输入的密码不一致'
      return
    }
    busy.value = true
    try {
      await workspace.setTabCryptoPassword(
        tab.value.id,
        currentPassword.value,
        password.value,
      )
      password.value = ''
      password2.value = ''
      currentPassword.value = ''
    } catch (e) {
      error.value = errorMessage(e)
    } finally {
      busy.value = false
    }
    return
  }

  if (!password.value) {
    error.value = '请输入此工作区的加密密码'
    return
  }
  busy.value = true
  try {
    const ok = await workspace.unlockTabCrypto(tab.value.id, password.value)
    if (!ok) {
      error.value = '加密密码错误'
      password.value = ''
      await nextTick(() => inputRef.value?.focus())
      return
    }
    password.value = ''
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <Teleport to="body">
    <div
      v-if="open && tab"
      class="mask"
      role="dialog"
      aria-modal="true"
      @mousedown.self="onClose"
    >
      <form class="card stack" @submit.prevent="submit" @mousedown.stop>
        <div class="dialog-head row">
          <div>
            <div class="eyebrow">WORKSPACE CRYPTO</div>
            <h2>{{ isSetup ? '设置工作区加密密码' : '解锁工作区加密' }}</h2>
          </div>
          <button
            v-if="!isSetup"
            type="button"
            class="icon-close"
            aria-label="关闭"
            :disabled="busy"
            @click="onClose"
          >
            ×
          </button>
        </div>
        <p class="muted">
          <template v-if="isSetup">
            首次添加 / 打开「{{ tab.name }}」须先设置加密密码（至少 8 位），完成后才会启用笔记读写。
            数据密钥经 Argon2 包装后写入 <code>.nw-crypto.json</code>（不含密码），换电脑用同一密码解锁。
            若目录里已有加密笔记，请在「原加密密码」填入当初的密码。
          </template>
          <template v-else>
            「{{ tab.name }}」需要解锁。本次运行期间解锁过可免输；重启后请再输入加密密码。
          </template>
        </p>

        <label v-if="isSetup" class="stack">
          <span class="tech-label">原加密密码（已有加密笔记时必填；全新目录可留空）</span>
          <input
            v-model="currentPassword"
            type="password"
            autocomplete="off"
            :disabled="busy"
          />
        </label>

        <label class="stack">
          <span class="tech-label">{{ isSetup ? '新加密密码' : '加密密码' }}</span>
          <input
            ref="inputRef"
            v-model="password"
            type="password"
            autocomplete="off"
            :placeholder="isSetup ? '至少 8 个字符' : '此 Tab 的笔记加密密码'"
            :disabled="busy"
          />
        </label>

        <label v-if="isSetup" class="stack">
          <span class="tech-label">确认加密密码</span>
          <input
            v-model="password2"
            type="password"
            autocomplete="new-password"
            :disabled="busy"
          />
        </label>

        <p v-if="error" class="err">{{ error }}</p>
        <div class="row wrap">
          <button type="submit" class="primary" :disabled="busy">
            {{ isSetup ? '保存并启用加密' : '解锁此工作区' }}
          </button>
          <button v-if="!isSetup" type="button" :disabled="busy" @click="onClose">关闭</button>
        </div>
      </form>
    </div>
  </Teleport>
</template>

<style scoped>
.mask {
  position: fixed;
  inset: 0;
  z-index: 220;
  display: grid;
  place-items: center;
  padding: 1rem;
  background: rgb(0 0 0 / 45%);
}
.card {
  width: min(400px, 96vw);
  padding: 1.25rem 1.2rem;
  border-radius: var(--radius-lg);
  border: 1px solid var(--border);
  background: var(--bg-elevated);
  box-shadow: var(--shadow);
}
.dialog-head {
  justify-content: space-between;
  align-items: flex-start;
  gap: 0.5rem;
}
.icon-close {
  border: none;
  background: transparent;
  font-size: 1.4rem;
  line-height: 1;
  padding: 0.15rem 0.45rem;
  color: var(--muted);
  flex-shrink: 0;
}
.icon-close:hover {
  color: var(--text);
}
.eyebrow {
  font-family: var(--font-mono);
  font-size: 0.62rem;
  letter-spacing: 0.14em;
  color: var(--accent);
}
h2 {
  margin: 0.2rem 0 0;
  font-size: 1.05rem;
  font-family: var(--font-mono);
}
.err {
  margin: 0;
  color: var(--danger);
  font-size: 0.85rem;
  font-family: var(--font-mono);
}
.tech-label {
  font-family: var(--font-mono);
  font-size: 0.72rem;
  letter-spacing: 0.08em;
  color: var(--muted);
}
.wrap {
  flex-wrap: wrap;
}
</style>
