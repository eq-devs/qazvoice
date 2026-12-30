// Generated from eq-devs/qazvoice-models catalog.json. Used when the remote
// catalog cannot be fetched (first start offline, network blocked…).

/// The catalog shipped with this plugin version.
const String defaultCatalogJson = r'''
{
  "schema": 1,
  "updated": "2026-12-30",
  "models": {
    "tts-kk": {
      "version": 2,
      "kind": "tts",
      "release": "tts-kk-v2",
      "name": {
        "en": "Kazakh voice",
        "kk": "Қазақша дауыс"
      },
      "license": "CC-BY-4.0",
      "attribution": "Kazakh voice: Piper kk_KZ-issai-high, trained on data from Mussakhojayeva, S., Janaliyeva, A., Mirzakhmetov, A., Khassanov, Y., Varol, H.A. (2021) \"KazakhTTS: An Open-Source Kazakh Text-to-Speech Synthesis Dataset\", Proc. Interspeech 2021, ISSAI, Nazarbayev University, Kazakhstan. CC BY 4.0. The ONNX file is split into two (text encoder and vocoder); the weights are unchanged.",
      "minPlugin": "0.0.5",
      "ramMb": 400,
      "files": [
        {
          "name": "voice.encoder.onnx",
          "size": 69465808,
          "sha256": "1adf6b4f4ff7fff1f5ef305e8a8682a7c725e99c8c89ea9a4f6bde1e27351a9c",
          "zst": {
            "size": 64484843,
            "sha256": "b7d66d4e734d1dfefc942015ce2a608e51758b81fd25a8a60c20e69fb17c5584"
          }
        },
        {
          "name": "voice.decoder.onnx",
          "size": 58419025,
          "sha256": "0e5fe36bfde2632c66ec4a79d3905796da0efb5184045b669ad9e293fd920c7d",
          "zst": {
            "size": 54326141,
            "sha256": "ee8d73a33e7e4327fd39273ddc5a9ad59a9f4b32f0678c21bb1e18fad843a003"
          }
        },
        {
          "name": "voice.onnx.json",
          "size": 5990,
          "sha256": "f270341357a31da4b6d21570d65011477b0cb33c7f3c73aa179215cae5c4a95f"
        }
      ],
      "mirrors": [
        "https://github.com/eq-devs/qazvoice-models/releases/download/{release}/{file}"
      ]
    },
    "stt-kk": {
      "version": 1,
      "kind": "stt",
      "release": "stt-kk-v1",
      "name": {
        "en": "Kazakh speech recognition",
        "kk": "Қазақша сөйлеуді тану"
      },
      "license": "CC-BY-4.0 AND MIT",
      "attribution": "Speech recognition: NVIDIA stt_kk_ru_fastconformer_hybrid_large (CC BY 4.0), converted to ONNX and quantized. Voice activity detection: Silero VAD (MIT).",
      "minPlugin": "0.0.1",
      "ramMb": 600,
      "files": [
        {
          "name": "encoder.onnx",
          "size": 171863370,
          "sha256": "edfb1f3d8d56e315f303d53008797c8fb03f790a025614efaff7bfece7e0b84e",
          "zst": {
            "size": 131918928,
            "sha256": "42310b42ff621828a5e9e89a66ef93e6241b76a3708b14aa16cb808227d0efe9"
          }
        },
        {
          "name": "decoder_joint.onnx",
          "size": 21350212,
          "sha256": "157f9b5aee5e13dfae595f5860d4c9833b94dec0139ee592766e4f0c11b1c99b",
          "zst": {
            "size": 19640206,
            "sha256": "034104c76fa325877c628ed6af08f13b5681a88a4dea9b052f57788d63a703ea"
          }
        },
        {
          "name": "tokens.txt",
          "size": 15366,
          "sha256": "d296e1a77da9cfd3934dff6bd496b4e5f03850c18a9c528ada96fc749b2b3599"
        },
        {
          "name": "model.json",
          "size": 266,
          "sha256": "6cb3ca688bb3422e0365ff19f84ce608c8bbdd168ed27faa3a5af6f8673ca138"
        },
        {
          "name": "silero_vad.onnx",
          "size": 2327524,
          "sha256": "2623a2953f6ff3d2c1e61740c6cdb7168133479b267dfef114a4a3cc5bdd788f",
          "zst": {
            "size": 1814725,
            "sha256": "3556b39550a4fb7ea81f4d4daebc280aee79a3ef99b76830d6ce37df467969b2"
          }
        }
      ],
      "mirrors": [
        "https://github.com/eq-devs/qazvoice-models/releases/download/{release}/{file}"
      ]
    },
    "punct-kk": {
      "version": 1,
      "kind": "punct",
      "release": "punct-kk-v1",
      "name": {
        "en": "Punctuation",
        "kk": "Тыныс белгілері"
      },
      "license": "Apache-2.0",
      "attribution": "Punctuation: 1-800-BAD-CODE/xlm-roberta_punctuation_fullstop_truecase (Apache-2.0), vocabulary pruned and quantized.",
      "minPlugin": "0.0.1",
      "ramMb": 300,
      "files": [
        {
          "name": "model.onnx",
          "size": 113264068,
          "sha256": "c996a14eb04294d79ba61763258da43a940876f834293d1109c90e4053c51e46",
          "zst": {
            "size": 74969315,
            "sha256": "6070b04e6c7e3d2fdbf61f22ff27c7921c0df122d01fbe6812c3da4cd56157fa"
          }
        },
        {
          "name": "sp.model",
          "size": 994647,
          "sha256": "74c0a695cc04174f0c907544706dd5e06c57c4b6dcd788e1e75f6990f275d264",
          "zst": {
            "size": 373612,
            "sha256": "d9520be84d3903251333373c7e11db184465d8622629b5c5c1dd2f94b4724e5d"
          }
        },
        {
          "name": "config.yaml",
          "size": 531,
          "sha256": "fb27ec0ddc253655cd89aee3de9976a4c6b5d1b3a6a6e8fdcb511f7a522dde00"
        }
      ],
      "mirrors": [
        "https://github.com/eq-devs/qazvoice-models/releases/download/{release}/{file}"
      ]
    },
    "stt-kk-giga": {
      "version": 1,
      "kind": "stt",
      "release": "stt-kk-giga-v1",
      "name": {
        "en": "Kazakh speech recognition (high accuracy)",
        "kk": "Қазақша сөйлеуді тану (жоғары дәлдік)"
      },
      "license": "MIT",
      "attribution": "Speech recognition: GigaAM Multilingual by Sber AI (MIT), quantized to int8. Voice activity detection: Silero VAD (MIT).",
      "minPlugin": "0.0.4",
      "ramMb": 500,
      "files": [
        {
          "name": "model.onnx",
          "size": 319455599,
          "sha256": "07a0c051d38384ccd9c113a36293bbb716a7d342a45ff4aab9ac182258b785c5",
          "zst": {
            "size": 251159340,
            "sha256": "977cafffa82f13d584a8ed4d142b7194da05e43dd459aab9ad58bdc6ecd05bd6"
          }
        },
        {
          "name": "model.json",
          "size": 554,
          "sha256": "d8d92d9646383b088be39a0123c8d42b48a56f529a125e081528288b268d3cba"
        },
        {
          "name": "tokens.txt",
          "size": 393,
          "sha256": "4d130287892e1099fedfb3f93c4b4cf8a263151158801680b28977d1be4133f4"
        },
        {
          "name": "silero_vad.onnx",
          "size": 2327524,
          "sha256": "2623a2953f6ff3d2c1e61740c6cdb7168133479b267dfef114a4a3cc5bdd788f",
          "zst": {
            "size": 1814725,
            "sha256": "3556b39550a4fb7ea81f4d4daebc280aee79a3ef99b76830d6ce37df467969b2"
          }
        }
      ],
      "mirrors": [
        "https://github.com/eq-devs/qazvoice-models/releases/download/{release}/{file}"
      ]
    },
    "stt-kk-tiny": {
      "version": 1,
      "kind": "stt",
      "release": "stt-kk-tiny-v1",
      "name": {
        "en": "Kazakh speech recognition (compact)",
        "kk": "Қазақша сөйлеуді тану (шағын)"
      },
      "license": "Apache-2.0 AND MIT",
      "attribution": "Speech recognition: TinyASR kk-ky by Telegram (Apache-2.0), trained primarily on YODAS v3 (ESPnet, CC BY 3.0). Voice activity detection: Silero VAD (MIT).",
      "minPlugin": "0.0.9",
      "ramMb": 250,
      "files": [
        {
          "name": "kk-ky.tzf",
          "size": 42249763,
          "sha256": "10a4794ec58ad81a25be9e41e15c06f7a0e8fb567091730cdf69309a50a094fd",
          "zst": {
            "size": 37662685,
            "sha256": "12c6b36fb9f0d04cfee7de0a237ca3605b476cc024d9abcb15bae587bba0417f"
          }
        },
        {
          "name": "silero_vad.onnx",
          "size": 2204103,
          "sha256": "f6f4407b41e05e277e7f5cfd9b9ae957b1dfe763c6076a934734c0b448e09b31",
          "zst": {
            "size": 1811743,
            "sha256": "d9e01f0c110a8f283adbc187f742422795a4fe52d50173667a47fc1521eeb756"
          }
        }
      ],
      "mirrors": [
        "https://github.com/eq-devs/qazvoice-models/releases/download/{release}/{file}"
      ]
    }
  }
}
''';
