<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import Modal from './Modal.vue'
import { JIcon } from '@jannchie/icons-vue'
import { IconRefresh } from '@jannchie/icons'
import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { PRESETS, TARGETS, useTranslator } from '../composables/useTranslator'
import { useFukidashi } from '../composables/useFukidashi'

const emit = defineEmits<{ close: [] }>()
const { config, listModels } = useTranslator()
const { game } = useFukidashi()
const gameName = computed(() => game.value?.split(/[\\/]/).pop() ?? '')

/**
 * 按游戏存的一段文字（用语集、剧情笔记）：打开时读一次，改动停顿片刻后自动保存。
 * `saved` 把保存结果换成提示语；抛错时提示错误、这次不保存。
 */
function perGame(load: string, save: string, saved: (r: unknown) => string) {
  const text = ref('')
  const note = ref('')
  const bad = ref(false)
  // 刚从磁盘读来的内容，不必再存回去
  let pristine: string | null = null
  let timer: number | undefined

  async function reload() {
    if (!game.value) return
    const v = await invoke<string>(load, { path: game.value }).catch(() => '')
    pristine = v
    text.value = v
  }

  watch(text, (v) => {
    if (!game.value || v === pristine) return
    pristine = null
    const path = game.value
    clearTimeout(timer)
    timer = window.setTimeout(async () => {
      try {
        note.value = saved(await invoke(save, { path, text: v }))
        bad.value = false
      } catch (e) {
        note.value = `${e}，未保存`
        bad.value = true
      }
    }, 500)
  })

  return { text, note, bad, reload }
}

const glossary = perGame('glossary_text', 'set_glossary', (n) => `已保存 ${n} 条`)
const notes = perGame('notes_text', 'set_notes', () => '已保存')

// 后台整理更新了笔记和用语集：正在编辑的那一栏不打断，别的重新读取
let unlisten: UnlistenFn | undefined
listen<{ kind: string; game?: string }>('fukidashi://event', ({ payload: p }) => {
  if (p.kind !== 'notes' || p.game !== game.value) return
  const editing = document.activeElement?.id
  if (editing !== 'glossary') glossary.reload()
  if (editing !== 'notes') notes.reload()
}).then((f) => (unlisten = f))
onUnmounted(() => unlisten?.())

const models = ref<string[]>([])
const loading = ref(false)
const error = ref('')

/** 与 translate.rs 的 Template::for_config 一致：Sakura / GalTransl 译简中时用固定格式，不附带剧情笔记 */
const sakura = computed(() => {
  const m = config.value.model.toLowerCase()
  return (m.includes('sakura') || m.includes('galtransl')) && config.value.target === '简体中文'
})

const preset = computed(() => PRESETS.find((p) => p.url === config.value.baseUrl)?.label ?? '')

async function refresh() {
  loading.value = true
  error.value = ''
  try {
    models.value = await listModels(config.value.baseUrl, config.value.apiKey)
    // 还没选模型时默认选第一个，省一步
    if (!config.value.model && models.value.length) config.value.model = models.value[0]
  } catch (e) {
    models.value = []
    error.value = String(e)
  } finally {
    loading.value = false
  }
}

// 换了服务地址，模型列表就要重新拉
let timer: number | undefined
watch(
  () => [config.value.baseUrl, config.value.apiKey],
  () => {
    clearTimeout(timer)
    timer = window.setTimeout(refresh, 400)
  },
)

onMounted(() => {
  refresh()
  glossary.reload()
  notes.reload()
})
</script>

<template>
  <Modal title="翻译" :width="460" @close="emit('close')">
    <label class="toggle">
      <input v-model="config.enabled" type="checkbox" />
      实时翻译正文
    </label>

    <div class="field">
      <div class="label-row">
        <label for="svc">服务</label>
        <span class="presets">
          <button v-for="p in PRESETS" :key="p.label" class="preset" :class="{ on: preset === p.label }"
                  @click="config.baseUrl = p.url">
            {{ p.label }}
          </button>
        </span>
      </div>
      <input id="svc" v-model.trim="config.baseUrl" spellcheck="false"
             placeholder="http://127.0.0.1:11434/v1" />
    </div>

    <div class="field">
      <div class="label-row">
        <label for="model">模型</label>
        <button class="ibtn" :disabled="loading" data-tip="重新读取模型列表" aria-label="刷新模型列表" @click="refresh">
          <JIcon :icon="IconRefresh" />
        </button>
      </div>
      <select id="model" v-model="config.model" :disabled="!models.length && !config.model">
        <option v-if="!models.length && !config.model" value="">（没有可用模型）</option>
        <!-- 服务暂时连不上时也保留已选的模型，不要把配置冲掉 -->
        <option v-if="config.model && !models.includes(config.model)" :value="config.model">
          {{ config.model }}
        </option>
        <option v-for="m in models" :key="m" :value="m">{{ m }}</option>
      </select>
      <p v-if="error" class="hint bad">{{ error }}</p>
    </div>

    <div class="row">
      <div class="field">
        <label for="target">译成</label>
        <select id="target" v-model="config.target">
          <option v-for="t in TARGETS" :key="t" :value="t">{{ t }}</option>
        </select>
      </div>
      <div class="field">
        <label for="ctx">上下文句数</label>
        <select id="ctx" v-model.number="config.context">
          <option v-for="n in [0, 1, 3, 5, 8, 16, 32]" :key="n" :value="n">{{ n }}</option>
        </select>
      </div>
    </div>

    <div class="field">
      <label for="summary">剧情整理模型</label>
      <select id="summary" v-model="config.summaryModel">
        <option value="">（不整理）</option>
        <option v-if="config.summaryModel && !models.includes(config.summaryModel)" :value="config.summaryModel">
          {{ config.summaryModel }}
        </option>
        <option v-for="m in models" :key="m" :value="m">{{ m }}</option>
      </select>
    </div>

    <div class="field">
      <div class="label-row">
        <label for="notes">剧情笔记</label>
        <span v-if="gameName" class="game" :title="game ?? ''">{{ gameName }}</span>
      </div>
      <textarea id="notes" v-model="notes.text.value" rows="5" :disabled="!game"
                :placeholder="game ? '蓮：女，以妻子身份住进炬燵堂。' : '连上游戏后可以为它编辑剧情笔记'" />
      <p v-if="sakura && game" class="hint">Sakura 系列不使用剧情笔记</p>
      <p v-if="notes.note.value" class="hint" :class="{ bad: notes.bad.value }">{{ notes.note.value }}</p>
    </div>

    <div class="field">
      <div class="label-row">
        <label for="glossary">用语集 <span class="format">原词->译词 #备注</span></label>
        <span v-if="gameName" class="game" :title="game ?? ''">{{ gameName }}</span>
      </div>
      <textarea id="glossary" v-model="glossary.text.value" rows="5" spellcheck="false" :disabled="!game"
                :placeholder="game ? '蓮さん->莲小姐 #女主角\n炬燵堂->暖桌堂' : '连上游戏后可以为它编辑用语集'" />
      <p v-if="glossary.note.value" class="hint" :class="{ bad: glossary.bad.value }">{{ glossary.note.value }}</p>
    </div>

    <div class="field">
      <label for="key">API Key <span class="format">可选</span></label>
      <input id="key" v-model.trim="config.apiKey" type="password" spellcheck="false" />
    </div>
  </Modal>
</template>

<style scoped>
.presets {
  display: flex;
  gap: 4px;
}
.preset {
  padding: 2px 8px;
  font-size: 11.5px;
  color: var(--muted);
  border-color: var(--line-soft);
}
.preset:hover {
  color: var(--ink);
  background: var(--hover);
}
.preset.on,
.preset.on:hover {
  color: var(--accent);
  background: var(--accent-soft);
  border-color: color-mix(in srgb, var(--accent) 45%, transparent);
}

.row {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 12px;
}

.bad {
  color: var(--danger);
}

.format {
  margin-left: 6px;
  font-weight: 400;
  color: var(--muted);
}

.game {
  max-width: 60%;
  overflow: hidden;
  font-size: 11.5px;
  color: var(--muted);
  white-space: nowrap;
  text-overflow: ellipsis;
}
</style>
