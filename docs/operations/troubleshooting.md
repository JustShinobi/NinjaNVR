# Solução de Problemas

Estrutura inicial reservada para diagnóstico e resolução de problemas comuns.

::: info Em construção
O conteúdo detalhado desta seção será documentado em breve.
:::

## Tópicos Previstos

- Diagnóstico de conectividade RTSP e codecs de câmera
- Ajuste de falsos positivos de movimento ou detecção
- Inspeção de logs e métricas de saúde no Console Web

## Reproduzir a retenção de memória após atraso no live MSE

Execute no diretório raiz. O teste usa fragmentos fMP4 sintéticos e dois clientes em memória.

```sh
CARGO_BUILD_JOBS=2 cargo test --locked -p ninjanvr-server --lib \
  mse_hub::tests::pump_client_session_releases_resync_gop_after_next_keyframe -- --exact --nocapture
```

O teste alterna o atraso entre os clientes por três rodadas. Após cada
ressincronização, confere a ordem dos fragmentos e conta os buffers dos
quadros-chave substituídos que ainda têm referências. Os dois últimos pontos
da saída registram essa mesma contagem após fechar cada sessão. A medição
acompanha a propriedade dos buffers em memória e independe do RSS do processo.
