<?php

// Built at run time: the static reader can't see these components.
$components = json_decode(file_get_contents(__DIR__ . '/components.json'), true);
$components['cache'] = ['class' => 'yii\caching\FileCache'];

return [
    'id' => 'dynamic',
    'basePath' => dirname(__DIR__),
    'components' => $components,
];
