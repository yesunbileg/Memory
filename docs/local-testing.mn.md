# Локалд шинэчлэх, extension холбох, тест хийх

Командуудыг repository-ийн хавтсанд ажиллуулна. Доорх жишээ `data/conversations.sqlite` архивыг ашиглана. Өөр архивтай бол бүх `ai-memory` командын өмнө `--db /бүтэн/зам/archive.sqlite` нэмнэ; өргөтгөл, Codex/OpenCode-ийн нэмэлт, MCP бүгд ижил архив ашиглах ёстой.

## 1. Кодоо шинэчлэх

```bash
git switch main
git pull --ff-only
uv sync --frozen --extra login --extra tui
```

Linux x86-64 дээр өдөр тутам ашиглах Rust-first суулгац:

```bash
wheel_dir="$(mktemp -d)"
bash scripts/build_linux_wheel.sh "$wheel_dir"
uv pip install --python .venv/bin/python --reinstall --no-deps --link-mode copy "$wheel_dir"/*.whl
.venv/bin/ai-memory --native-launcher-protocol
.venv/bin/mem --mem-native-launcher-protocol
```

Энэ нь архив, нэвтрэлтийн файлыг өөрчлөхгүй. `uv sync` дахин ажиллуулахад
checkout-ийн portable хувилбар сууна. Шинэ checkout-ийн кодоор ажиллахдаа
дээрх wheel-ийг дахин build хийж суулгана. Бусад платформд portable суулгац
хэвээр. Rust launcher хэвлэгдсэн нь бүх команд Python-гүй болсон гэсэн үг
биш. [Аль хэсэг Rust ашиглаж байгааг энд харна](rust-whole-app-migration.md).

`login` нэмэлт нь суулгасан хөтчийн нэвтрэлтийг уншина. Өмнөх архив, notebook болон нэвтрэлтийн файлаа үргэлжлүүлэн ашиглана.

Google ашиглахгүй үндсэн шалгалт:

```bash
.venv/bin/ai-memory demo --output data/local-demo
.venv/bin/python scripts/mcp_smoke.py --db data/local-demo/conversations.sqlite
```

Энэ нь тусдаа хиймэл архивт Codex/OpenCode-ийн 2 яриа, 5 мессеж импортлоно. MCP-ийн гурван хэрэгслийн жагсаалт, архивын төлөв болон хоосон асуултын хариуг шалгана. Дахин ажиллуулахад мессеж давхардахгүй.

## 2. Extension суулгах эсвэл шинэчлэх

1. Chromium хөдөлгүүрийн 125 буюу түүнээс шинэ хувилбартай Brave дээр `brave://extensions/` нээнэ (`chrome://extensions/` мөн болно).
2. **Developer mode** асаана.
3. **Load unpacked** → repository доторх `vendor/hstry/extension` хавтсыг сонгоно.
4. Өмнө суулгасан бол **Reload** дарна. Дүрсийг дараад жижиг цонхны Settings хэсэгт харагдах хувилбар `vendor/hstry/extension/manifest.json` дахь `version`-тай таарах ёстой.

ZIP хэрэгтэй бол:

```bash
.venv/bin/python scripts/package_extension.py
```

Команд үүсгэсэн ZIP-ийн зам, хувилбар, SHA-256-г хэвлэнэ. Задалсан, `manifest.json` нь шууд дотроо байгаа хавтсыг **Load unpacked**-д сонгоно. Багцад icon, UI, provider код болон төслийн ба upstream MIT лиценз орно; token, connection/auth файл, тест болон хувийн архив орохгүй.

## 3. Компьютертэй холбох

```bash
.venv/bin/ai-memory --db data/conversations.sqlite connect --extension-id YOUR_EXTENSION_ID --browser brave
```

Linux дээр ажиллана. `YOUR_EXTENSION_ID`-ийн оронд Extensions хуудаст харуулсан 32 үсэгтэй ID-г оруулна. Хөтөчдөө тааруулж `brave`, `chrome` эсвэл `chromium` сонгоно. Хэрэгслийн мөрийн **AI Memory** дүрсийг дарахад бүртгүүлсэн архив автоматаар холбогдоно. Холбогдохгүй бол **Settings → Check connection** дарна. Өөр архив сонгохдоо **Connect a different archive manually**-г ашиглана. Хөтөч локал програмыг өөрөө асаана. Terminal-ийг нээлттэй байлгах шаардлагагүй. Хуучин bearer файлтай бол шинэ файл үүсгэж дахин холбоно. [Дэлгэрэнгүй](native-pairing.md).

## 4. Сайтын жагсаалтын сонголтыг шалгах

Туршилтын бүртгэл, цэвэр локал архив ашиглаж, хуваарьт цуглуулгыг түр зогсооно. Тэр хөтчийн профайлаар нэвтэрсэн байна. Жишээ нь ChatGPT-д нэг төсөл, дотор нь нэг яриа, төслөөс гадуур хоёр дан яриаг туршилтад бэлдэнэ. Хөтчийн хэрэгслийн мөрөөс **AI Memory** дүрсийг дарна. [Алхам бүрийн тайлбар](extension-setup.mn.md).

| Үйлдэл | Хүлээгдэх үр дүн |
| --- | --- |
| ChatGPT-ийн хуудсан дээр **List mode** асаах | Хажуугийн жагсаалтад сонгох нүднүүд гарна. Шинэ таб нээгдэхгүй. |
| Задлаагүй төсөл болон нэг дан яриаг чагтлах | Хоёр сонголт шууд хадгалагдана. Архивын ярианы тоо өөрчлөгдөхгүй. |
| **List mode** унтраагаад дахин асаах | Нүднүүд алга болоод буцаж гарна. Өмнөх сонголт хэвээр. |
| Үйлчилгээг идэвхжүүлээд **Sync now** дарах | Төслийн яриа, сонгосон дан яриа архивт орно. Нөгөө дан яриа орохгүй. |
| Төсөл, ярианы чагтыг арилгах | Шинээр юу ч цуглуулахгүй. Өмнөх архив хэвээр. |

Архивын төлөвийг `ai-memory --db PATH status` командаар шалгана. Хадгалсан яриаг харахдаа `mem --db PATH` ажиллуулаад `/chats` нээнэ. Энэ туршилтад NotebookLM холбоогүй архив ашиглана.

## 5. NotebookLM-д өөрийн Brave-аар нэвтрэх

Brave-ийн ашиглах profile дээрээ NotebookLM-д нэвтэрсэн байна. Дараа нь:

```bash
.venv/bin/notebooklm login --browser-cookies brave
.venv/bin/ai-memory check
```

Chrome/Firefox бол `brave`-ийг `chrome`/`firefox` гэж солино. Profile сонгох бол `--browser-cookies 'brave::Profile 1'`; олон Google account-тай бол `--account YOUR_EMAIL` нэмнэ. Desktop keyring түгжээтэй байвал эхлээд өөрийн desktop session-д unlock хийнэ.

Холбогдсон архивт NotebookLM ба Google Docs-ийн нэвтрэлтийг нэг удаа шинэчлэх бол `mem` дотор `/login`, эсвэл `ai-memory --db PATH google-login` ажиллуулна. Хоёуланг тусад нь шалгах боловч Docs sync-ийг идэвхжүүлэхгүй. Энэ команд архивын хувийн нэвтрэлтийг шинэчилнэ, өмнөх гадаад storage файлыг өөрчлөхгүй.

Хэрэв `NOTEBOOKLM_HOME` эсвэл тусгай storage файлаа SDK-ээр үргэлжлүүлэн удирдах бол SDK-ийн login командыг хэрэглэнэ. Тусгай файлтай login жишээ: `notebooklm login --browser-cookies brave --storage /private/path/storage_state.json`. MCP болон sync хийхэд ижил нэвтрэлтийн тохиргоо ашиглана. Дахин нэвтрэхдээ шинэ notebook үүсгэх шаардлагагүй. Анхны notebook тохиргоо бол [README](../README.md#connect-notebooklm)-ийн `init --notebook-id` алхмыг ашиглана.

Хиймэл өгөгдлөөр туршихдаа хоосон notebook зориуд үүсгэж ID-г нь ав. Локал гаралтын хавтас мөн хоосон байна. Нэр нь таарсан notebook эсвэл хуучин архив ашиглахгүй.

```bash
.venv/bin/python scripts/live_demo.py --notebook-id YOUR_EMPTY_DEMO_NOTEBOOK_ID --output data/new-live-demo
```

`live_notebooklm_test: executed_review_answer` гарвал хүсэлт гүйцэтгэсэн гэсэн үг. Хариултын SQLite/NotebookLM шийдвэрүүд source-той таарч байгааг шалгана. Free-form хариулт доторх conversation ID-г дангаар нь баталгаатай гэж үзэхгүй; structured source/segment reference болон эх архивтай тулгана.

`preview ID` нь илгээх масктай текстийг локалд харуулна. Архивт байгаа бүх чат ижил нийтлэх дүрмээр явна. Гараар нийтлэхдээ `mem` дотор `/sync` эсвэл терминалаас `ai-memory sync` ажиллуулна. [Локал шалгалт, нөөцлөлт ба сэргээх](archive-backup.md).

Зөвхөн локалд туршихдаа NotebookLM холбоогүй туршилтын архив ашиглана. Холбосон архивын автомат нийтлэлийг `/auto off` командаар зогсооно.

Upload хийх хувилбарт танигдсан API key, password/token, cookie, JWT болон private key-ийн нууц утгыг урттай нь тэнцүү тооны `*` тэмдэгтээр солино. Нэр, хашилт, бусад текст, мөрийн шилжилт хадгалагдана. SQLite болон локал Markdown export эх текстээ хадгална. Архив бүр `ARCHIVE.sqlite.files/sync/` хавтастай бөгөөд тэнд илгээх масктай snapshot хадгалагдана. Таних дүрэмд хамрагдаагүй нууц байж болох тул нийтлэхээс өмнө эх яриагаа шалгана.

Google дээр өмнө хадгалсан source алга болбол автоматаар дахин илгээхгүй, retrieval-д ашиглахгүй. Дахин илгээхээр шийдвэл `ai-memory republish SEGMENT_ID` командаар тухайн segment-ийг зааж дараа нь `ai-memory sync` ажиллуулна.

## 6. Codex ба OpenCode-ийн локал нэмэлт

[Суулгах заавар, командууд](local-hooks.md)-ыг Codex эсвэл OpenCode ажилладаг компьютер дээрээ гүйцэтгэнэ. Codex-ийн **нэг локал нэмэлт** нь яриа хадгалах `Stop` үйлдэл болон memory MCP серверийг хамтад нь суулгана. Codex дотор `/hooks` нээж тухайн үйлдлийг шалгаад зөвшөөрнө. OpenCode-д өөрийн SQLite санг зааж тусдаа нэмэлт суулгана. Энэ нь `session.idle` үйл явдлаар зөвхөн тухайн яриаг уншина.

Туршилтын нэг богино яриаг дуусгаад ижил архив дээр `ai-memory status` ажиллуулж тоог шалгана. Хадгалсан яриаг `mem` дотор `/chats`-аар харна. Хуучин яриаг нэг удаа оруулах бол:

```bash
.venv/bin/ai-memory collect codex ~/.codex/sessions
.venv/bin/ai-memory collect opencode ~/.local/share/opencode
.venv/bin/ai-memory status
```

`~/.codex/archived_sessions` дотор хэрэгтэй яриа байвал түүнийг тусад нь `collect codex` командад өгнө.

## 7. MCP болон хөгжүүлэлтийн тест

Codex-д нэмэлтийн хамт ирсэн MCP серверийг ашиглана. OpenCode-ийн байгаа тохиргоонд [OpenCode 2](../config/opencode-v2.json.example), эсвэл [хуучин OpenCode](../config/opencode.json.example) жишээний зөвхөн memory server entry-г нэгтгэнэ. OpenCode 2 нь `mcp.servers`, хуучин client нь `mcp` map ашиглана. Executable/DB замыг солиод MCP холболтоо restart хийнэ. Agent-д `memory_status` болон өмнөх ярианы талаар `memory_ask` дуудаж шалгуулна. [Agent ашиглах заавар](agent-instructions.md)-ыг нэмнэ.

```bash
.venv/bin/python scripts/check.py
```

Энэ нэг команд Python lint/format, бүх Python тест, extension-ийн бүх Node тестийг ажиллуулна. Код засах үед хэрэгтэй formatter болон project-ийн файлуудын үүргийг [development](development.md)-д тайлбарласан. Prettier нь зөвхөн хөгжүүлэлтийн npm dependency; app ажиллуулахад npm install шаардлагагүй.

Optional browser UI шалгалт нь Playwright library болон таны суулгасан Brave/Chrome-ийг ашиглана; Google login хийхгүй, хувийн profile нээхгүй:

```bash
.venv/bin/python scripts/extension_ui_check.py --browser-executable /usr/bin/chromium
xvfb-run -a .venv/bin/python scripts/extension_toolbar_check.py --browser-executable /usr/bin/chromium
```

Browser автоматаар олдохгүй бол `--browser-executable /бүтэн/зам/browser` нэмнэ. Зургууд `data/ui-check/`-д гарна. Эхний тест хөтчийн API-г дуурайлган хуудсуудыг шалгана. Хоёр дахь нь тусгаарласан profile-д өргөтгөл суулгаж toolbar-ийг шалгана. Аль аль нь бодит account-ын API-г шалгахгүй.

Одоогоор Claude Code/Gemini CLI local adapter байхгүй. Gemini organized category, бодит Google quota, урт хугацааны login, Монгол retrieval чанарыг бүрэн батлагдсан гэж тэмдэглэхгүй. Гол V1 урсгалын regression болон суулгах алхмуудыг [validation](validation.md)-д бүртгэнэ.


## 8. Туршилтын Google Docs incremental sync

Google Docs-ийн энэ сонголт албан ёсны REST API биш, Docs editor-ийн private web endpoint ашигладаг. Анхны шилжилтэд бүтэн сегментүүд upload хийнэ; дараа нь зөвхөн өөрчлөлтийн patch илгээхээр зориулагдсан. Идэвхжүүлэх болон сэргээх алхмуудын өмнө [дэлгэрэнгүй заавар](google-docs-incremental-sync.mn.md)-ыг унш. Жинхэнэ archive дээр хийхээс өмнө backup авч, synthetic archive болон хоосон demo notebook-оор турш.
