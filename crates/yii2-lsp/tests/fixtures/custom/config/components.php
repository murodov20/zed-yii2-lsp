<?php
use acme\services\Billing;

return [
    'billing' => [
        '__class' => Billing::class,
    ],
    'search' => new \acme\services\Search(),
    'geo' => fn(): \acme\services\Geo => new \acme\services\Geo(),
    'cache' => [
        'class' => 'yii\caching\FileCache',
    ],
];
