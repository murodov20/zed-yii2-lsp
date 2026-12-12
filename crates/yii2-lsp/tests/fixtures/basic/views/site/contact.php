<?php
/** @var yii\web\View $this */
/** @var app\models\ContactForm $model */

use yii\helpers\Url;
use yii\widgets\ActiveForm;

$form = ActiveForm::begin(['action' => Url::to(['site/contact'])]);
echo $form->field($model, 'email');
echo $form->field($model, 'name');
ActiveForm::end();
