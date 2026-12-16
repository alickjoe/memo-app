import { spawn, ChildProcess } from 'child_process'
import path from 'path'
import fs from 'fs'
import { app } from 'electron'
import http from 'http'

const DEFAULT_PORT = 8765
const EXE_NAME = process.platform === 'win32' ? 'backend.exe' : 'backend'

let backendProcess: ChildProcess | null = null
let backendUrl = ''

// 查找可用端口
function findFreePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = http.createServer()
    server.listen(0, '127.0.0.1', () => {
      const address = server.address()
      if (address && typeof address !== 'string') {
        const port = address.port
        server.close(() => resolve(port))
      } else {
        reject(new Error('Failed to get port'))
      }
    })
    server.on('error', reject)
  })
}

// 后端启动命令：打包后用 resources/backend/backend.exe；开发模式优先已编译产物，否则 cargo run
function getBackendCommand(): { cmd: string; args: string[]; cwd?: string } {
  if (app.isPackaged) {
    return { cmd: path.join(process.resourcesPath, 'backend', EXE_NAME), args: [] }
  }
  const crateDir = path.join(__dirname, '..', 'backend')
  for (const profile of ['release', 'debug']) {
    const exe = path.join(crateDir, 'target', profile, EXE_NAME)
    if (fs.existsSync(exe)) {
      return { cmd: exe, args: [] }
    }
  }
  return { cmd: 'cargo', args: ['run', '--release', '--manifest-path', path.join(crateDir, 'Cargo.toml')], cwd: crateDir }
}

// 等待后端就绪
function waitForBackend(url: string, maxRetries = 60): Promise<void> {
  return new Promise((resolve, reject) => {
    let retries = 0
    const retry = (err: Error): void => {
      if (retries < maxRetries) {
        retries++
        setTimeout(check, 500)
      } else {
        reject(err)
      }
    }
    const check = (): void => {
      http.get(`${url}/api/health`, (res) => {
        res.resume()
        if (res.statusCode === 200) {
          resolve()
        } else {
          retry(new Error('Backend health check failed'))
        }
      }).on('error', () => retry(new Error('Backend failed to start')))
    }
    check()
  })
}

// 启动 Rust 后端
export async function startBackend(): Promise<string> {
  // 优先复用已运行的后端（dev.ps1 可能已启动）
  const defaultUrl = `http://127.0.0.1:${DEFAULT_PORT}`
  try {
    await waitForBackend(defaultUrl, 1)
    console.log(`[Backend Bridge] Reusing existing backend at ${defaultUrl}`)
    backendUrl = defaultUrl
    return backendUrl
  } catch {
    // 没有已运行的后端，启动新实例
  }

  const port = await findFreePort()
  backendUrl = `http://127.0.0.1:${port}`
  const { cmd, args, cwd } = getBackendCommand()
  console.log(`[Backend Bridge] Starting: ${cmd} ${args.join(' ')}`)

  backendProcess = spawn(cmd, args, {
    cwd,
    env: { ...process.env, BACKEND_PORT: String(port) },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  })
  backendProcess.stdout?.on('data', (data: Buffer) => {
    console.log(`[Backend] ${data.toString().trim()}`)
  })
  backendProcess.stderr?.on('data', (data: Buffer) => {
    console.error(`[Backend Error] ${data.toString().trim()}`)
  })
  backendProcess.on('exit', (code: number | null) => {
    console.log(`[Backend] exited with code ${code}`)
    backendProcess = null
  })

  // cargo run 首次编译较慢，开发模式放宽等待时间
  await waitForBackend(backendUrl, app.isPackaged ? 60 : 600)
  console.log(`[Backend] started at ${backendUrl}`)
  return backendUrl
}

// 停止后端：先请求优雅关闭，3 秒内未退出则强制结束
export async function stopBackend(): Promise<void> {
  const proc = backendProcess
  if (!proc) {
    return
  }
  try {
    await fetch(`${backendUrl}/api/shutdown`, { method: 'POST' })
  } catch {
    // 忽略错误，直接 kill
  }
  const exited = await new Promise<boolean>((resolve) => {
    if (proc.exitCode !== null) {
      resolve(true)
      return
    }
    const timer = setTimeout(() => resolve(false), 3000)
    proc.once('exit', () => {
      clearTimeout(timer)
      resolve(true)
    })
  })
  if (!exited && !proc.killed) {
    proc.kill('SIGKILL')
  }
  backendProcess = null
}

// 获取后端 URL
export function getBackendUrl(): string {
  return backendUrl
}
