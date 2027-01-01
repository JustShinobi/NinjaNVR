# Gravação & Retenção

Estrutura inicial reservada para políticas de gravação contínua, eventos e retenção de disco.

::: info Em construção
O conteúdo detalhado desta seção será documentado em breve.
:::

## Tópicos Previstos

- Gravação 24/7 em segmentos MP4
- Retenção por dias e limpeza automática
## Exportação de clipes

A janela inclui o instante inicial e exclui o final. Se a janela estiver
totalmente sem gravações, a exportação retorna erro. Gravações vizinhas fora
do intervalo ficam de fora. Quando há gravações dos dois lados de uma lacuna,
elas mantêm sua posição no tempo.

Segmentos inteiros compatíveis são remuxados. Um corte dentro de um segmento é
transcodificado para respeitar os limites da janela. As rotas síncrona e
assíncrona compartilham as vagas de processamento. Janelas longas recebem um
prazo maior até o teto de duas horas por execução. Um timeout retorna erro sem
publicar um clipe parcial.
