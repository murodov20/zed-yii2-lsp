<?php
use yii\helpers\ArrayHelper;

$base = [
    'id' => 'acme',
    'basePath' => dirname(__DIR__) . '/src',
    'vendorPath' => dirname(__DIR__) . '/vendor',
    'components' => require __DIR__ . '/components.php',
];

return ArrayHelper::merge($base, [
    'components' => [
        'redis' => ['class' => getenv('REDIS_CLASS')],
    ],
]);
