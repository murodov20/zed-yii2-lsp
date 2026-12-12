<?php
namespace acme\services;

use Yii;

class Billing extends \yii\base\Component
{
    public function charge()
    {
        return Yii::$app->search;
    }
}
